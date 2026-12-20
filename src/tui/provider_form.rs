//! Declarative, adaptive TUI form for adding and editing OpenAI-compatible API providers.
//!
//! Architecture designed for easy UI/UX iteration:
//! - [`PROFILES`]: Single table defining built-in cloud/custom provider presets and defaults.
//! - [`ProviderFormState::visible_fields`]: Single source of truth for field order and
//!   adaptive visibility (cloud profiles show minimal fields; `Custom` shows URL/ID/Auth;
//!   `Customize` expands all advanced options).
//! - [`ProviderFormState::handle_key`] / [`ProviderFormState::handle_paste`]: Pure state
//!   machine returning [`FormAction`] with zero RPC/terminal side effects.
//! - [`render_provider_form`]: Read-only renderer supporting wide split-preview (`>= 96` cols)
//!   and compact single-column (`< 96` cols) layouts.

use super::{
    canvas::Canvas,
    hit_map::HitMap,
    layout::{Placement, Rect},
    markdown::{Face, Span},
    theme::Theme,
    transcript::clip,
};
use crate::rpc::pb;
use serde_json::Value;
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

/// Width threshold for side-by-side Form + Live Preview split layout.
const WIDE_SPLIT_MIN_WIDTH: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApiProtocol {
    OpenAiCompat,
    AnthropicApi,
    GeminiApi,
}

/// Declarative definition of a well-known API provider profile.
#[derive(Clone, Copy, Debug)]
pub(super) struct ProfileSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub display_name: &'static str,
    pub protocol: ApiProtocol,
    /// Underlying backend preset name (`openai`, `deepseek`, `openrouter`, `local`, `anthropic`, `gemini`).
    pub backend_preset: &'static str,
    pub default_base_url: &'static str,
    pub default_auth: FormAuthMode,
    pub default_env_var: &'static str,
    pub default_model: &'static str,
    /// Minimal top-level fields shown before expanding `Customize`.
    pub is_custom: bool,
    pub timeout_hint: &'static str,
    pub dialect_hint: &'static str,
}

/// Ordered list of profiles displayed in the top chip bar.
/// To add/reorder/rename profiles, edit ONLY this table.
pub(super) const PROFILES: &[ProfileSpec] = &[
    ProfileSpec {
        id: "openai",
        label: "OpenAI",
        display_name: "OpenAI",
        protocol: ApiProtocol::OpenAiCompat,
        backend_preset: "openai",
        default_base_url: "https://api.openai.com/v1",
        default_auth: FormAuthMode::ApiKey,
        default_env_var: "OPENAI_API_KEY",
        default_model: "",
        is_custom: false,
        timeout_hint: "120s",
        dialect_hint: "developer · max_completion_tokens",
    },
    ProfileSpec {
        id: "claude",
        label: "Claude",
        display_name: "Claude API",
        protocol: ApiProtocol::AnthropicApi,
        backend_preset: "anthropic",
        default_base_url: "https://api.anthropic.com/v1",
        default_auth: FormAuthMode::ApiKey,
        default_env_var: "ANTHROPIC_API_KEY",
        default_model: "",
        is_custom: false,
        timeout_hint: "120s",
        dialect_hint: "anthropic messages · thinking · x-api-key",
    },
    ProfileSpec {
        id: "gemini",
        label: "Gemini",
        display_name: "Gemini API",
        protocol: ApiProtocol::GeminiApi,
        backend_preset: "gemini",
        default_base_url: "https://generativelanguage.googleapis.com/v1beta",
        default_auth: FormAuthMode::ApiKey,
        default_env_var: "GEMINI_API_KEY",
        default_model: "",
        is_custom: false,
        timeout_hint: "120s",
        dialect_hint: "gemini REST · thinking · x-goog-api-key",
    },
    ProfileSpec {
        id: "deepseek",
        label: "DeepSeek",
        display_name: "DeepSeek",
        protocol: ApiProtocol::OpenAiCompat,
        backend_preset: "deepseek",
        default_base_url: "https://api.deepseek.com/v1",
        default_auth: FormAuthMode::ApiKey,
        default_env_var: "DEEPSEEK_API_KEY",
        default_model: "",
        is_custom: false,
        timeout_hint: "120s",
        dialect_hint: "system · max_tokens · reasoning",
    },
    ProfileSpec {
        id: "openrouter",
        label: "OpenRouter",
        display_name: "OpenRouter",
        protocol: ApiProtocol::OpenAiCompat,
        backend_preset: "openrouter",
        default_base_url: "https://openrouter.ai/api/v1",
        default_auth: FormAuthMode::ApiKey,
        default_env_var: "OPENROUTER_API_KEY",
        default_model: "",
        is_custom: false,
        timeout_hint: "120s",
        dialect_hint: "system · max_tokens · reasoning",
    },
    ProfileSpec {
        id: "custom",
        label: "Custom",
        display_name: "",
        protocol: ApiProtocol::OpenAiCompat,
        backend_preset: "local",
        default_base_url: "",
        default_auth: FormAuthMode::Optional,
        default_env_var: "",
        default_model: "",
        is_custom: true,
        timeout_hint: "300s",
        dialect_hint: "system · max_tokens · local/compat",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FormAuthMode {
    Optional,
    ApiKey,
    EnvVar,
}

impl FormAuthMode {
    pub(super) const ALL: [Self; 3] = [Self::Optional, Self::ApiKey, Self::EnvVar];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Optional => "optional",
            Self::ApiKey => "api_key",
            Self::EnvVar => "env",
        }
    }

    pub(super) fn cycle(self, forward: bool) -> Self {
        let idx = Self::ALL.iter().position(|m| *m == self).unwrap_or(0);
        let next = if forward {
            (idx + 1) % Self::ALL.len()
        } else {
            (idx + Self::ALL.len() - 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}

/// Every interactive row in the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FieldId {
    Profile,
    BaseUrl,
    Id,
    AuthMode,
    ApiKey,
    EnvVar,
    CustomizeToggle,
    Model,
    Account,
    DisplayName,
    Header,
    ContextWindow,
    MaxTokens,
    ExtraBody,
}

impl FieldId {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Profile => "Profile",
            Self::BaseUrl => "Base URL",
            Self::Id => "ID",
            Self::AuthMode => "Auth",
            Self::ApiKey => "API Key",
            Self::EnvVar => "Env Var",
            Self::CustomizeToggle => "Customize",
            Self::Model => "Model",
            Self::Account => "Account",
            Self::DisplayName => "Name",
            Self::Header => "Header",
            Self::ContextWindow => "Context",
            Self::MaxTokens => "Max Tokens",
            Self::ExtraBody => "Extra JSON",
        }
    }

    pub(super) fn is_text(self) -> bool {
        matches!(
            self,
            Self::BaseUrl
                | Self::Id
                | Self::ApiKey
                | Self::EnvVar
                | Self::Model
                | Self::Account
                | Self::DisplayName
                | Self::Header
                | Self::ContextWindow
                | Self::MaxTokens
                | Self::ExtraBody
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProbeStatus {
    Idle,
    Testing,
    Ok {
        latency_ms: u64,
        models: Vec<String>,
        detail: String,
    },
    Failed(String),
}

#[derive(Clone, Debug)]
pub(super) struct SavePayload {
    pub provider_id: String,
    pub upsert_provider: pb::UpsertProviderRequest,
    pub extra_account: Option<pb::UpsertAccountRequest>,
}

/// Pure action emitted by [`ProviderFormState::handle_key`].
#[derive(Clone, Debug)]
pub(super) enum FormAction {
    None,
    Probe {
        seq: u64,
        request: pb::TestProviderRequest,
        /// Optional `/v1`-appended fallback if the raw URL returns 404.
        fallback_v1_url: Option<String>,
    },
    Save(SavePayload),
    Cancel,
}

/// Pure, self-contained state machine for the API Provider form.
#[derive(Clone, Debug)]
pub(super) struct ProviderFormState {
    pub editing: bool,
    pub profile_idx: usize,
    pub focused: FieldId,
    pub customize_open: bool,

    // Editable field values
    pub id: String,
    pub id_touched: bool,
    pub base_url: String,
    pub auth_mode: FormAuthMode,
    pub api_key: String,
    pub reveal_secret: bool,
    pub env_var: String,
    pub model: String,
    pub model_chip_idx: Option<usize>,
    pub account_identity: String,
    pub display_name: String,
    pub header: String,
    pub context_window: String,
    pub max_tokens: String,
    pub extra_body: String,

    // Cursor byte-offset (char index) for the currently focused text field
    pub cursor_char: usize,

    // Live probe & validation feedback
    pub probe: ProbeStatus,
    pub probe_seq: u64,
    pub last_probed_url: String,
    pub discovered_models: Vec<String>,
    pub validation_error: Option<String>,
    pub saving: bool,
    pub auto_v1_notice: Option<String>,
}

impl ProviderFormState {
    /// Creates a blank "Add API Provider" form defaulting to the first profile (`OpenAI`).
    pub(super) fn new_add() -> Self {
        let mut form = Self {
            editing: false,
            profile_idx: 0,
            focused: FieldId::Profile,
            customize_open: false,
            id: String::new(),
            id_touched: false,
            base_url: String::new(),
            auth_mode: FormAuthMode::ApiKey,
            api_key: String::new(),
            reveal_secret: false,
            env_var: String::new(),
            model: String::new(),
            model_chip_idx: None,
            account_identity: String::new(),
            display_name: String::new(),
            header: String::new(),
            context_window: String::new(),
            max_tokens: String::new(),
            extra_body: String::new(),
            cursor_char: 0,
            probe: ProbeStatus::Idle,
            probe_seq: 0,
            last_probed_url: String::new(),
            discovered_models: Vec::new(),
            validation_error: None,
            saving: false,
            auto_v1_notice: None,
        };
        form.apply_profile(0);
        form.focused = FieldId::Profile;
        form
    }

    /// Creates an "Edit API Provider" form pre-filled from proto `ProviderInfo` / `AccountStatus`.
    pub(super) fn from_existing(
        provider: &pb::ProviderInfo,
        account: Option<&pb::AccountStatus>,
    ) -> Self {
        let id = provider.id.clone();
        let endpoint = provider.endpoint.clone().unwrap_or_default();
        let preset_str = provider.preset.as_deref().unwrap_or_default();
        let name = provider.name.clone();
        let default_model = provider.default_model.clone();
        let context_window = provider
            .context_window
            .map(|n| n.to_string())
            .unwrap_or_default();
        let api_key_env = account
            .and_then(|a| a.api_key_env.clone())
            .unwrap_or_default();
        let account_identity = account
            .and_then(|a| a.identity.as_deref().or(a.label.as_deref()))
            .filter(|s| !s.is_empty() && *s != id)
            .unwrap_or_default()
            .to_owned();

        let profile_idx = match provider.kind.as_str() {
            "anthropic_api" => PROFILES
                .iter()
                .position(|p| p.protocol == ApiProtocol::AnthropicApi),
            "gemini_api" => PROFILES
                .iter()
                .position(|p| p.protocol == ApiProtocol::GeminiApi),
            _ => None,
        }
        .or_else(|| {
            PROFILES
                .iter()
                .position(|p| !p.is_custom && (p.id == id || p.default_base_url == endpoint))
        })
        .or_else(|| {
            PROFILES
                .iter()
                .position(|p| !p.is_custom && p.backend_preset == preset_str)
        })
        .unwrap_or(PROFILES.len() - 1);

        let auth_mode = if !api_key_env.is_empty() {
            FormAuthMode::EnvVar
        } else if provider.auth_mode == pb::AuthMode::Optional as i32 {
            FormAuthMode::Optional
        } else {
            FormAuthMode::ApiKey
        };

        let mut form = Self {
            editing: true,
            profile_idx,
            focused: if PROFILES[profile_idx].is_custom {
                FieldId::BaseUrl
            } else if auth_mode == FormAuthMode::EnvVar {
                FieldId::EnvVar
            } else {
                FieldId::ApiKey
            },
            customize_open: true,
            id,
            id_touched: true,
            base_url: endpoint,
            auth_mode,
            api_key: String::new(),
            reveal_secret: false,
            env_var: api_key_env,
            model: default_model,
            model_chip_idx: None,
            account_identity,
            display_name: name,
            header: String::new(),
            context_window,
            max_tokens: String::new(),
            extra_body: String::new(),
            cursor_char: 0,
            probe: ProbeStatus::Idle,
            probe_seq: 0,
            last_probed_url: String::new(),
            discovered_models: Vec::new(),
            validation_error: None,
            saving: false,
            auto_v1_notice: None,
        };
        form.sync_cursor_to_end();
        form
    }

    pub(super) fn profile(&self) -> &'static ProfileSpec {
        &PROFILES[self.profile_idx.min(PROFILES.len() - 1)]
    }

    fn apply_profile(&mut self, idx: usize) {
        self.profile_idx = idx.min(PROFILES.len() - 1);
        let p = self.profile();
        self.base_url = p.default_base_url.to_owned();
        self.auth_mode = p.default_auth;
        self.env_var = p.default_env_var.to_owned();
        self.model = p.default_model.to_owned();
        self.model_chip_idx = None;
        self.display_name = p.display_name.to_owned();
        if !self.editing {
            self.id = if p.is_custom {
                String::new()
            } else {
                p.id.to_owned()
            };
            self.id_touched = false;
        }
        self.probe = ProbeStatus::Idle;
        self.discovered_models.clear();
        self.last_probed_url.clear();
        self.validation_error = None;
        self.auto_v1_notice = None;
    }

    /// Single source of truth for field order & adaptive visibility.
    ///
    /// - Cloud profiles (`OpenAI`, `Claude`, `Gemini`, `DeepSeek`, `OpenRouter`):
    ///   Only `Profile` + credential row (`API Key` or `Env Var`) + `Customize` toggle.
    /// - `Custom` (Strata, llama.cpp, Ollama, vLLM, gateways):
    ///   `Profile` + `Base URL` + `ID` + `Auth` + optional key/env + `Customize` toggle.
    /// - Expanding `Customize` reveals the remaining fields cleanly below it.
    pub(super) fn visible_fields(&self) -> Vec<FieldId> {
        let p = self.profile();
        let mut fields = Vec::with_capacity(14);
        if !self.editing {
            fields.push(FieldId::Profile);
        }
        if p.is_custom {
            fields.push(FieldId::BaseUrl);
            if !self.editing {
                fields.push(FieldId::Id);
            }
            fields.push(FieldId::AuthMode);
            match self.auth_mode {
                FormAuthMode::Optional => {}
                FormAuthMode::ApiKey => fields.push(FieldId::ApiKey),
                FormAuthMode::EnvVar => fields.push(FieldId::EnvVar),
            }
        } else {
            match self.auth_mode {
                FormAuthMode::EnvVar => fields.push(FieldId::EnvVar),
                FormAuthMode::ApiKey | FormAuthMode::Optional => fields.push(FieldId::ApiKey),
            }
        }

        fields.push(FieldId::CustomizeToggle);

        if self.customize_open {
            if !p.is_custom {
                if !self.editing {
                    fields.push(FieldId::Id);
                }
                fields.push(FieldId::BaseUrl);
                fields.push(FieldId::AuthMode);
            }
            fields.push(FieldId::Model);
            fields.push(FieldId::Account);
            fields.push(FieldId::DisplayName);
            fields.push(FieldId::Header);
            fields.push(FieldId::ContextWindow);
            fields.push(FieldId::MaxTokens);
            fields.push(FieldId::ExtraBody);
        }
        fields
    }

    fn text_field(&self, field: FieldId) -> Option<&str> {
        match field {
            FieldId::BaseUrl => Some(&self.base_url),
            FieldId::Id => Some(&self.id),
            FieldId::ApiKey => Some(&self.api_key),
            FieldId::EnvVar => Some(&self.env_var),
            FieldId::Model => Some(&self.model),
            FieldId::Account => Some(&self.account_identity),
            FieldId::DisplayName => Some(&self.display_name),
            FieldId::Header => Some(&self.header),
            FieldId::ContextWindow => Some(&self.context_window),
            FieldId::MaxTokens => Some(&self.max_tokens),
            FieldId::ExtraBody => Some(&self.extra_body),
            _ => None,
        }
    }

    fn text_field_mut(&mut self, field: FieldId) -> Option<&mut String> {
        match field {
            FieldId::BaseUrl => Some(&mut self.base_url),
            FieldId::Id => Some(&mut self.id),
            FieldId::ApiKey => Some(&mut self.api_key),
            FieldId::EnvVar => Some(&mut self.env_var),
            FieldId::Model => Some(&mut self.model),
            FieldId::Account => Some(&mut self.account_identity),
            FieldId::DisplayName => Some(&mut self.display_name),
            FieldId::Header => Some(&mut self.header),
            FieldId::ContextWindow => Some(&mut self.context_window),
            FieldId::MaxTokens => Some(&mut self.max_tokens),
            FieldId::ExtraBody => Some(&mut self.extra_body),
            _ => None,
        }
    }

    fn sync_cursor_to_end(&mut self) {
        self.cursor_char = self
            .text_field(self.focused)
            .map(|s| s.chars().count())
            .unwrap_or(0);
    }

    fn ensure_focus_visible(&mut self) {
        let fields = self.visible_fields();
        if !fields.contains(&self.focused) {
            self.focused = fields.first().copied().unwrap_or(FieldId::Profile);
        }
        self.sync_cursor_to_end();
    }

    fn move_focus(&mut self, forward: bool) -> FormAction {
        let prev = self.focused;
        let fields = self.visible_fields();
        if fields.is_empty() {
            return FormAction::None;
        }
        let idx = fields.iter().position(|f| *f == prev).unwrap_or(0);
        let next_idx = if forward {
            (idx + 1) % fields.len()
        } else {
            (idx + fields.len() - 1) % fields.len()
        };
        self.focused = fields[next_idx];
        self.sync_cursor_to_end();

        // Auto-probe when leaving Base URL after entering/modifying a valid URL.
        if prev == FieldId::BaseUrl && self.focused != FieldId::BaseUrl {
            let normalized = normalize_base_url(&self.base_url);
            if !normalized.is_empty()
                && normalized != self.last_probed_url
                && (normalized.starts_with("http://") || normalized.starts_with("https://"))
            {
                self.base_url = normalized;
                return self.start_probe();
            }
        }
        FormAction::None
    }

    /// Suggested provider ID when the user leaves ID blank.
    pub(super) fn effective_id(&self) -> String {
        let trimmed = self.id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        let p = self.profile();
        if !p.is_custom {
            return p.id.to_owned();
        }
        suggest_id_from_url(&self.base_url)
    }

    pub(super) fn effective_base_url(&self) -> String {
        normalize_base_url(&self.base_url)
    }

    pub(super) fn env_var_is_set(var: &str) -> bool {
        let trimmed = var.trim();
        !trimmed.is_empty()
            && std::env::var(trimmed)
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
    }

    /// Handles a pasted string (trimmed for URL/key/single-line fields).
    pub(super) fn handle_paste(&mut self, text: &str) -> FormAction {
        if self.saving {
            return FormAction::None;
        }
        let cleaned: String = text
            .chars()
            .filter(|ch| !ch.is_control() || *ch == ' ')
            .collect();
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            return FormAction::None;
        }
        if !self.focused.is_text() {
            // If focused on Profile when pasting, route paste to the primary text input!
            let target = if self.profile().is_custom {
                FieldId::BaseUrl
            } else if self.auth_mode == FormAuthMode::EnvVar {
                FieldId::EnvVar
            } else {
                FieldId::ApiKey
            };
            self.focused = target;
            self.sync_cursor_to_end();
        }
        let focused = self.focused;
        let to_insert = if focused == FieldId::BaseUrl {
            normalize_base_url(cleaned)
        } else {
            cleaned.to_owned()
        };
        let cursor = self.cursor_char;
        if let Some(buf) = self.text_field_mut(focused) {
            let byte_idx = char_to_byte_idx(buf, cursor);
            buf.insert_str(byte_idx, &to_insert);
            self.cursor_char = cursor + to_insert.chars().count();
        }
        if focused == FieldId::Id {
            self.id_touched = true;
        }
        if focused == FieldId::Model {
            self.model_chip_idx = None;
        }
        self.validation_error = None;
        FormAction::None
    }

    /// Handles a single key press event.
    pub(super) fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> FormAction {
        use crossterm::event::{KeyCode, KeyModifiers};
        if self.saving {
            return if key.code == KeyCode::Esc {
                FormAction::Cancel
            } else {
                FormAction::None
            };
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::Esc => return FormAction::Cancel,
            KeyCode::Char('c') if ctrl && !alt => return FormAction::Cancel,
            KeyCode::Char('s' | 'S') if ctrl && !alt => return self.try_build_save(),
            KeyCode::Char('t' | 'T') if ctrl && !alt => return self.start_probe(),
            KeyCode::Char('r' | 'R') if ctrl && !alt => {
                self.reveal_secret = !self.reveal_secret;
                return FormAction::None;
            }
            KeyCode::Up => return self.move_focus(false),
            KeyCode::Down => return self.move_focus(true),
            KeyCode::BackTab => return self.move_focus(false),
            KeyCode::Tab if shift => return self.move_focus(false),
            KeyCode::Tab => {
                // On cloud profile API Key / Env Var row, Tab conveniently toggles Key <-> Env Var
                // when Customize is collapsed; otherwise advances focus.
                if !self.profile().is_custom
                    && !self.customize_open
                    && matches!(self.focused, FieldId::ApiKey | FieldId::EnvVar)
                {
                    if self.auth_mode == FormAuthMode::EnvVar {
                        self.auth_mode = FormAuthMode::ApiKey;
                        self.focused = FieldId::ApiKey;
                    } else {
                        self.auth_mode = FormAuthMode::EnvVar;
                        if self.env_var.trim().is_empty() {
                            self.env_var = self.profile().default_env_var.to_owned();
                        }
                        self.focused = FieldId::EnvVar;
                    }
                    self.sync_cursor_to_end();
                    return FormAction::None;
                }
                return self.move_focus(true);
            }
            KeyCode::Enter if !ctrl && !alt => match self.focused {
                FieldId::CustomizeToggle => {
                    self.customize_open = !self.customize_open;
                    self.ensure_focus_visible();
                    return FormAction::None;
                }
                FieldId::Profile => {
                    return self.move_focus(true);
                }
                _ => {
                    let fields = self.visible_fields();
                    let is_last_before_customize = fields
                        .iter()
                        .position(|f| *f == self.focused)
                        .is_some_and(|i| {
                            fields.get(i + 1) == Some(&FieldId::CustomizeToggle)
                                && !self.customize_open
                        });
                    if is_last_before_customize {
                        return self.try_build_save();
                    }
                    return self.move_focus(true);
                }
            },
            KeyCode::Left if !ctrl && !alt => match self.focused {
                FieldId::Profile => {
                    let next = (self.profile_idx + PROFILES.len() - 1) % PROFILES.len();
                    self.apply_profile(next);
                    return FormAction::None;
                }
                FieldId::AuthMode => {
                    self.auth_mode = self.auth_mode.cycle(false);
                    if self.auth_mode == FormAuthMode::EnvVar && self.env_var.trim().is_empty() {
                        self.env_var = self.profile().default_env_var.to_owned();
                    }
                    self.ensure_focus_visible();
                    return FormAction::None;
                }
                FieldId::Model if !self.discovered_models.is_empty() && self.cursor_char == 0 => {
                    self.cycle_model_chip(false);
                    return FormAction::None;
                }
                _ if self.focused.is_text() => {
                    self.cursor_char = self.cursor_char.saturating_sub(1);
                    return FormAction::None;
                }
                _ => return FormAction::None,
            },
            KeyCode::Right if !ctrl && !alt => match self.focused {
                FieldId::Profile => {
                    let next = (self.profile_idx + 1) % PROFILES.len();
                    self.apply_profile(next);
                    return FormAction::None;
                }
                FieldId::AuthMode => {
                    self.auth_mode = self.auth_mode.cycle(true);
                    if self.auth_mode == FormAuthMode::EnvVar && self.env_var.trim().is_empty() {
                        self.env_var = self.profile().default_env_var.to_owned();
                    }
                    self.ensure_focus_visible();
                    return FormAction::None;
                }
                FieldId::Model
                    if !self.discovered_models.is_empty()
                        && self.cursor_char == self.model.chars().count() =>
                {
                    self.cycle_model_chip(true);
                    return FormAction::None;
                }
                _ if self.focused.is_text() => {
                    let len = self
                        .text_field(self.focused)
                        .map(|s| s.chars().count())
                        .unwrap_or(0);
                    self.cursor_char = (self.cursor_char + 1).min(len);
                    return FormAction::None;
                }
                _ => return FormAction::None,
            },
            KeyCode::Char(' ') if !ctrl && !alt && self.focused == FieldId::CustomizeToggle => {
                self.customize_open = !self.customize_open;
                self.ensure_focus_visible();
                return FormAction::None;
            }
            KeyCode::Home | KeyCode::Char('a') if (key.code == KeyCode::Home || ctrl) && !alt => {
                if self.focused.is_text() {
                    self.cursor_char = 0;
                }
                return FormAction::None;
            }
            KeyCode::End | KeyCode::Char('e') if (key.code == KeyCode::End || ctrl) && !alt => {
                if self.focused.is_text() {
                    self.sync_cursor_to_end();
                }
                return FormAction::None;
            }
            KeyCode::Char('u') if ctrl && !alt => {
                let focused = self.focused;
                let cursor = self.cursor_char;
                let changed = if let Some(buf) = self.text_field_mut(focused) {
                    let byte_idx = char_to_byte_idx(buf, cursor);
                    buf.drain(..byte_idx);
                    Some(!buf.is_empty())
                } else {
                    None
                };
                if let Some(non_empty) = changed {
                    self.cursor_char = 0;
                    if focused == FieldId::Id {
                        self.id_touched = non_empty;
                    }
                    if focused == FieldId::Model {
                        self.model_chip_idx = None;
                    }
                    self.validation_error = None;
                }
                return FormAction::None;
            }
            KeyCode::Backspace => {
                let focused = self.focused;
                let cursor = self.cursor_char;
                if cursor > 0 {
                    let changed = if let Some(buf) = self.text_field_mut(focused) {
                        let end = char_to_byte_idx(buf, cursor);
                        let start = char_to_byte_idx(buf, cursor - 1);
                        buf.drain(start..end);
                        Some(!buf.is_empty())
                    } else {
                        None
                    };
                    if let Some(non_empty) = changed {
                        self.cursor_char = cursor - 1;
                        if focused == FieldId::Id {
                            self.id_touched = non_empty;
                        }
                        if focused == FieldId::Model {
                            self.model_chip_idx = None;
                        }
                        self.validation_error = None;
                    }
                }
                return FormAction::None;
            }
            KeyCode::Delete => {
                let focused = self.focused;
                let cursor = self.cursor_char;
                let changed = if let Some(buf) = self.text_field_mut(focused) {
                    let len = buf.chars().count();
                    if cursor < len {
                        let start = char_to_byte_idx(buf, cursor);
                        let end = char_to_byte_idx(buf, cursor + 1);
                        buf.drain(start..end);
                        Some(!buf.is_empty())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(non_empty) = changed {
                    if focused == FieldId::Id {
                        self.id_touched = non_empty;
                    }
                    if focused == FieldId::Model {
                        self.model_chip_idx = None;
                    }
                    self.validation_error = None;
                }
                return FormAction::None;
            }
            KeyCode::Char(ch) if !ctrl && !alt && !ch.is_control() => {
                let focused = self.focused;
                let cursor = self.cursor_char;
                let inserted = if let Some(buf) = self.text_field_mut(focused) {
                    if buf.len() < 4096 {
                        let byte_idx = char_to_byte_idx(buf, cursor);
                        buf.insert(byte_idx, ch);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if inserted {
                    self.cursor_char = cursor + 1;
                    if focused == FieldId::Id {
                        self.id_touched = true;
                    }
                    if focused == FieldId::Model {
                        self.model_chip_idx = None;
                    }
                    self.validation_error = None;
                }
                return FormAction::None;
            }
            _ => {}
        }
        FormAction::None
    }

    fn cycle_model_chip(&mut self, forward: bool) {
        // Chips: [discovered_models..., ""] (empty = auto)
        let total = self.discovered_models.len() + 1;
        let cur = self.model_chip_idx.unwrap_or(self.discovered_models.len());
        let next = if forward {
            (cur + 1) % total
        } else {
            (cur + total - 1) % total
        };
        if next < self.discovered_models.len() {
            self.model_chip_idx = Some(next);
            self.model = self.discovered_models[next].clone();
        } else {
            self.model_chip_idx = None;
            self.model.clear();
        }
        self.sync_cursor_to_end();
    }

    /// Applies an async probe result if its sequence matches the latest request.
    pub(super) fn apply_probe_result(
        &mut self,
        seq: u64,
        ok: bool,
        latency_ms: u64,
        models: Vec<String>,
        detail: String,
        corrected_url: Option<String>,
    ) {
        if seq != self.probe_seq {
            return;
        }
        if let Some(url) = corrected_url {
            self.base_url = url.clone();
            self.last_probed_url = url.clone();
            self.auto_v1_notice = Some(format!("Auto-appended /v1 ({url})"));
            if self.focused == FieldId::BaseUrl {
                self.sync_cursor_to_end();
            }
        }
        if ok {
            self.discovered_models = models.clone();
            self.probe = ProbeStatus::Ok {
                latency_ms,
                models,
                detail,
            };
        } else {
            self.probe = ProbeStatus::Failed(detail);
        }
    }

    fn start_probe(&mut self) -> FormAction {
        let base_url = self.effective_base_url();
        if base_url.is_empty() {
            self.probe = ProbeStatus::Failed("Base URL is required to test connection.".into());
            return FormAction::None;
        }
        let req = match self.build_upsert_provider_request(false) {
            Ok(req) => req,
            Err(err) => {
                self.probe = ProbeStatus::Failed(err);
                return FormAction::None;
            }
        };
        self.probe_seq = self.probe_seq.saturating_add(1);
        self.last_probed_url = base_url.clone();
        self.probe = ProbeStatus::Testing;
        self.auto_v1_notice = None;
        let fallback_v1_url = (self.profile().protocol != ApiProtocol::GeminiApi
            && !base_url.ends_with("/v1")
            && !base_url.ends_with("/openai")
            && !base_url.contains("/v1/"))
        .then(|| format!("{base_url}/v1"));
        FormAction::Probe {
            seq: self.probe_seq,
            request: pb::TestProviderRequest {
                target: Some(pb::test_provider_request::Target::Candidate(req)),
                account_id: None,
            },
            fallback_v1_url,
        }
    }

    fn try_build_save(&mut self) -> FormAction {
        let upsert_provider = match self.build_upsert_provider_request(true) {
            Ok(req) => req,
            Err(err) => {
                self.validation_error = Some(err);
                return FormAction::None;
            }
        };
        let provider_id = self.effective_id();
        let account_identity = self.account_identity.trim();
        let extra_account = if !account_identity.is_empty() {
            let label = account_identity
                .split('@')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(account_identity)
                .to_owned();
            Some(pb::UpsertAccountRequest {
                id: None,
                provider: provider_id.clone(),
                label: Some(label),
                identity: Some(account_identity.to_owned()),
                credentials: upsert_provider.initial_credentials.clone(),
                set_active: false,
            })
        } else {
            None
        };
        self.validation_error = None;
        self.saving = true;
        FormAction::Save(SavePayload {
            provider_id,
            upsert_provider,
            extra_account,
        })
    }

    fn build_upsert_provider_request(
        &self,
        strict_id: bool,
    ) -> std::result::Result<pb::UpsertProviderRequest, String> {
        let id = self.effective_id();
        if strict_id {
            validate_provider_id(&id)?;
        }
        let base_url = self.effective_base_url();
        if base_url.is_empty() {
            return Err("Base URL is required.".into());
        }
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            return Err("Base URL must start with http:// or https://".into());
        }

        let mut headers = HashMap::new();
        let header_raw = self.header.trim();
        if !header_raw.is_empty() {
            let (k, v) = header_raw
                .split_once(':')
                .ok_or_else(|| "Header must be formatted as 'Name: Value'".to_owned())?;
            let k = k.trim();
            let v = v.trim();
            if k.is_empty() {
                return Err("Header name cannot be empty.".into());
            }
            headers.insert(k.to_owned(), v.to_owned());
        }

        let context_window = parse_optional_u32(&self.context_window, "Context window")?;
        let max_tokens = parse_optional_u32(&self.max_tokens, "Max tokens")?;

        let extra_body_trimmed = self.extra_body.trim();
        let extra_body_json = if !extra_body_trimmed.is_empty() {
            let parsed: Value = serde_json::from_str(extra_body_trimmed)
                .map_err(|e| format!("Extra JSON is invalid: {e}"))?;
            if !parsed.is_object() {
                return Err("Extra JSON must be a JSON object (e.g. {\"key\": true}).".into());
            }
            Some(extra_body_trimmed.to_owned())
        } else {
            None
        };

        let pb_auth_mode = match self.auth_mode {
            FormAuthMode::Optional => pb::AuthMode::Optional as i32,
            FormAuthMode::ApiKey | FormAuthMode::EnvVar => pb::AuthMode::ApiKey as i32,
        };

        let api_key = match self.auth_mode {
            FormAuthMode::ApiKey => {
                let k = self.api_key.trim();
                (!k.is_empty()).then(|| k.to_owned())
            }
            _ => None,
        };
        let api_key_env = match self.auth_mode {
            FormAuthMode::EnvVar => {
                let v = self.env_var.trim();
                (!v.is_empty()).then(|| v.to_owned())
            }
            _ => None,
        };

        let has_creds = api_key.is_some() || api_key_env.is_some() || !headers.is_empty();
        let initial_credentials = has_creds.then_some(pb::AccountCredentials {
            api_key,
            api_key_env: api_key_env.clone(),
            headers,
            user_field: None,
            clear_api_key: false,
            clear_headers: false,
        });

        let p = self.profile();
        let name = {
            let n = self.display_name.trim();
            if !n.is_empty() {
                n.to_owned()
            } else if !p.display_name.is_empty() {
                p.display_name.to_owned()
            } else {
                id.clone()
            }
        };
        let default_model = {
            let m = self.model.trim();
            (!m.is_empty()).then(|| m.to_owned())
        };
        let default_api_key_env = api_key_env
            .or_else(|| (!p.default_env_var.is_empty()).then(|| p.default_env_var.to_owned()));

        let config = match p.protocol {
            ApiProtocol::OpenAiCompat => {
                let dialect = extra_body_json.map(|raw| pb::OpenAiCompatDialect {
                    extra_body_json: Some(raw),
                    ..Default::default()
                });
                pb::provider_spec::Config::OpenaiCompat(pb::OpenAiCompatConfig {
                    base_url,
                    preset: Some(p.backend_preset.to_owned()),
                    auth_mode: pb_auth_mode,
                    default_api_key_env,
                    api_key_header: None,
                    headers: HashMap::new(),
                    static_models: Vec::new(),
                    wire_api: "chat_completions".into(),
                    max_tokens,
                    context_window,
                    connect_timeout_secs: None,
                    first_byte_timeout_secs: None,
                    dialect,
                })
            }
            ApiProtocol::AnthropicApi => {
                pb::provider_spec::Config::AnthropicApi(pb::AnthropicApiConfig {
                    base_url,
                    auth_mode: pb_auth_mode,
                    default_api_key_env,
                    anthropic_version: None,
                    headers: HashMap::new(),
                    static_models: Vec::new(),
                    max_tokens,
                    context_window,
                    connect_timeout_secs: None,
                    first_byte_timeout_secs: None,
                    extra_body_json,
                })
            }
            ApiProtocol::GeminiApi => pb::provider_spec::Config::GeminiApi(pb::GeminiApiConfig {
                base_url,
                auth_mode: pb_auth_mode,
                default_api_key_env,
                api_key_header: None,
                headers: HashMap::new(),
                static_models: Vec::new(),
                max_tokens,
                context_window,
                connect_timeout_secs: None,
                first_byte_timeout_secs: None,
                extra_body_json,
            }),
        };

        let provider = pb::ProviderSpec {
            id: if id.is_empty() {
                "candidate".into()
            } else {
                id
            },
            name,
            version: "1".into(),
            default_model,
            capabilities: Some(pb::ProviderCapabilities {
                browser_auth: false,
                temporary_sessions: true,
                file_uploads: true,
                image_generation: false,
                web_usage: false,
                web_history_cleanup: false,
                native_tools: true,
                streaming: true,
                vision: true,
                reasoning: true,
                prompt_file_transport: false,
                inline_first_turn_prompt: false,
            }),
            config: Some(config),
        };

        Ok(pb::UpsertProviderRequest {
            provider: Some(provider),
            ensure_default_account: true,
            initial_credentials,
            // Never auto-switch active provider on save; return to /provider focused on it instead.
            set_active: false,
        })
    }
}

/// Normalizes a user-entered/pasted base URL:
/// - trims whitespace & trailing slashes
/// - strips accidental `/chat/completions` or `/models` suffixes
pub(super) fn normalize_base_url(raw: &str) -> String {
    let mut s = raw.trim().trim_end_matches('/').to_owned();
    for suffix in ["/chat/completions", "/messages", "/models"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim_end_matches('/').to_owned();
        }
    }
    s
}

fn suggest_id_from_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "custom".into();
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host_port = without_scheme.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    let port = host_port.split(':').nth(1);
    if host.is_empty() {
        return "custom".into();
    }
    if host == "localhost" || host == "127.0.0.1" {
        return match port {
            Some("11434") => "ollama".into(),
            Some(p) => format!("local-{p}"),
            None => "local".into(),
        };
    }
    let is_ip = host.chars().all(|c| c.is_ascii_digit() || c == '.');
    if is_ip {
        return match port {
            Some(p) => format!("local-{p}"),
            None => "local".into(),
        };
    }
    let slug: String = host
        .split('.')
        .find(|seg| !matches!(*seg, "api" | "www" | "v1"))
        .unwrap_or(host)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        "custom".into()
    } else {
        slug
    }
}

fn validate_provider_id(id: &str) -> std::result::Result<(), String> {
    if id.is_empty() {
        return Err("Provider ID is required.".into());
    }
    if id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("Provider ID must use only letters, digits, '-', '_', or '.'.".into());
    }
    Ok(())
}

fn parse_optional_u32(raw: &str, name: &str) -> std::result::Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val = trimmed
        .parse::<u32>()
        .map_err(|_| format!("{name} must be a positive integer."))?;
    if val == 0 {
        return Err(format!("{name} must be greater than 0."));
    }
    Ok(Some(val))
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Developer-friendly secret masking: keeps up to first 3 + last 4 chars when long enough.
pub(super) fn mask_secret(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    if n == 0 {
        return String::new();
    }
    if n <= 8 {
        return "•".repeat(n);
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[n - 4..].iter().collect();
    let dots = "•".repeat((n - 7).min(8));
    format!("{prefix}{dots}{suffix}")
}

/// Declarative placement for the bottom-anchored API Provider form.
pub(super) fn provider_form_placement(form: &ProviderFormState, workspace: Rect) -> Placement {
    let w = usize::from(workspace.w);
    let avail = usize::from(workspace.h);
    if w < 24 || avail < 4 {
        return Placement::BottomAnchored { max_h: 0 };
    }
    let wide = w >= WIDE_SPLIT_MIN_WIDTH;
    let left_w = if wide { (w * 60 / 100).max(52) } else { w };
    let right_w = if wide {
        w.saturating_sub(left_w + 1)
    } else {
        0
    };
    let fields = form.visible_fields();
    let preview_lines = if wide {
        build_preview_lines(form, right_w)
    } else {
        Vec::new()
    };
    let max_body = avail.saturating_sub(2).max(1);
    let desired_body = fields.len().max(preview_lines.len()).min(max_body);
    Placement::BottomAnchored {
        max_h: (2 + desired_body) as u16,
    }
}

/// Renders the API Provider form as a bottom-anchored overlay (wide 2-col or compact 1-col).
/// Returns the absolute terminal cursor position `(col, row)` when a text field is focused.
pub(super) fn render_provider_form(
    form: &ProviderFormState,
    canvas: &mut Canvas<'_>,
    rect: Rect,
    _hit_map: &mut HitMap,
    theme: &Theme,
) -> Option<(u16, u16)> {
    let w = usize::from(rect.w);
    let h = usize::from(rect.h);
    if w < 24 || h < 3 {
        return None;
    }
    canvas.clear(theme.text.into(), theme.background.into());

    let wide = w >= WIDE_SPLIT_MIN_WIDTH;
    let left_w = if wide { (w * 60 / 100).max(52) } else { w };
    let right_w = if wide {
        w.saturating_sub(left_w + 1)
    } else {
        0
    };

    let fields = form.visible_fields();
    let preview_lines = if wide {
        build_preview_lines(form, right_w)
    } else {
        Vec::new()
    };

    // Reserve 1 header row + 1 footer status/action row.
    let desired_body = h.saturating_sub(2).max(1);

    // Scroll field list if terminal height is very small.
    let focused_idx = fields.iter().position(|f| *f == form.focused).unwrap_or(0);
    let field_start = if fields.len() > desired_body {
        focused_idx.saturating_sub(desired_body.saturating_sub(1))
    } else {
        0
    };

    // Header row
    let title = if form.editing {
        format!(
            " Edit API Provider ({}) · ↑↓ field · Ctrl+T test · Ctrl+S save · Esc cancel",
            form.id
        )
    } else {
        " Add API Provider · ↑↓ field · ←→ select · Ctrl+T test · Ctrl+S save · Esc cancel".into()
    };
    canvas.draw_line_padded(
        0,
        0,
        &[Span {
            text: clip(&title, w),
            face: Face::ACCENT_BOLD,
        }],
        theme,
        false,
        rect.w,
    );

    let mut cursor_pos = None;
    if wide {
        canvas.draw_vline(
            left_w as u16,
            1,
            desired_body as u16,
            '│',
            theme.subtle.into(),
            theme.background.into(),
        );
    }

    for row_i in 0..desired_body {
        let local_y = 1 + row_i as u16;
        let (left_spans, row_cursor_col) = match fields.get(field_start + row_i) {
            Some(&field) => build_field_row(form, field, left_w),
            None => (Vec::new(), None),
        };
        if let Some(col) = row_cursor_col {
            cursor_pos = Some((
                rect.x + col.min(left_w.saturating_sub(1)) as u16,
                rect.y + local_y,
            ));
        }

        if wide {
            let mut left_c = canvas.sub(Rect::new(0, local_y, left_w as u16, 1));
            left_c.draw_line_padded(0, 0, &left_spans, theme, false, left_w as u16);
            let right_spans = preview_lines.get(row_i).map(Vec::as_slice).unwrap_or(&[]);
            let mut right_c =
                canvas.sub(Rect::new((left_w + 1) as u16, local_y, right_w as u16, 1));
            right_c.draw_line_padded(0, 0, right_spans, theme, false, right_w as u16);
        } else {
            canvas.draw_line_padded(0, local_y, &left_spans, theme, false, rect.w);
        }
    }

    // Bottom status / validation / action bar
    let footer_y = 1 + desired_body as u16;
    let footer_spans = build_footer_row(form, w);
    canvas.draw_line_padded(0, footer_y, &footer_spans, theme, false, rect.w);

    cursor_pos
}

fn build_field_row(
    form: &ProviderFormState,
    field: FieldId,
    max_w: usize,
) -> (Vec<Span>, Option<usize>) {
    let focused = form.focused == field;
    let marker = if focused { " › " } else { "   " };
    let label_col = 11usize;
    let label_text = if field == FieldId::CustomizeToggle {
        if form.customize_open {
            "▾ Customize"
        } else {
            "▸ Customize"
        }
    } else {
        field.label()
    };
    let padded_label = format!("{label_text:<width$}", width = label_col);

    let mut spans = vec![
        Span {
            text: marker.into(),
            face: if focused {
                Face::ACCENT_BOLD
            } else {
                Face::MUTED
            },
        },
        Span {
            text: padded_label,
            face: if focused {
                Face::HIGHLIGHT_BOLD
            } else if field == FieldId::CustomizeToggle {
                Face::ACCENT
            } else {
                Face::MUTED
            },
        },
        Span {
            text: " ".into(),
            face: Face::TEXT,
        },
    ];
    let prefix_w: usize = spans.iter().map(|s| s.text.width()).sum();
    let value_w = max_w.saturating_sub(prefix_w + 1);

    match field {
        FieldId::Profile => {
            for (idx, prof) in PROFILES.iter().enumerate() {
                if idx > 0 {
                    spans.push(Span {
                        text: " ".into(),
                        face: Face::TEXT,
                    });
                }
                let selected = idx == form.profile_idx;
                if selected {
                    spans.push(Span {
                        text: format!("[{}]", prof.label),
                        face: if focused {
                            Face::ACCENT_BOLD
                        } else {
                            Face::HIGHLIGHT_BOLD
                        },
                    });
                } else {
                    spans.push(Span {
                        text: prof.label.into(),
                        face: Face::MUTED,
                    });
                }
            }
            (spans, None)
        }
        FieldId::AuthMode => {
            for (idx, mode) in FormAuthMode::ALL.iter().enumerate() {
                if idx > 0 {
                    spans.push(Span {
                        text: "  ".into(),
                        face: Face::TEXT,
                    });
                }
                if *mode == form.auth_mode {
                    spans.push(Span {
                        text: format!("[{}]", mode.label()),
                        face: if focused {
                            Face::ACCENT_BOLD
                        } else {
                            Face::HIGHLIGHT_BOLD
                        },
                    });
                } else {
                    spans.push(Span {
                        text: mode.label().into(),
                        face: Face::MUTED,
                    });
                }
            }
            (spans, None)
        }
        FieldId::CustomizeToggle => {
            let summary = if form.customize_open {
                "Enter/Space collapse"
            } else if form.profile().is_custom {
                "model, account, name, headers, limits…"
            } else {
                "id, base_url, auth, model, account, headers…"
            };
            spans.push(Span {
                text: clip(summary, value_w),
                face: Face::MUTED,
            });
            (spans, None)
        }
        _ => {
            let raw = form.text_field(field).unwrap_or("");
            let is_secret = field == FieldId::ApiKey && !form.reveal_secret;
            let display_value = if is_secret {
                mask_secret(raw)
            } else {
                raw.to_owned()
            };

            let placeholder: Option<String> = match field {
                FieldId::BaseUrl => Some("http://localhost:8080/v1".into()),
                FieldId::Id => Some(format!("auto: {}", form.effective_id())),
                FieldId::ApiKey => {
                    if form.editing {
                        Some("(keep existing key; type to replace)".into())
                    } else if form.profile().is_custom {
                        Some("(optional)".into())
                    } else {
                        let env = form.profile().default_env_var;
                        let env_hint = if ProviderFormState::env_var_is_set(env) {
                            format!("paste key  (Tab: use ${env} ✓)")
                        } else {
                            format!("paste key  (Tab: use ${env})")
                        };
                        Some(env_hint)
                    }
                }
                FieldId::EnvVar => {
                    let env = form.profile().default_env_var;
                    Some(if env.is_empty() {
                        "e.g. MY_API_KEY".into()
                    } else {
                        env.into()
                    })
                }
                FieldId::Model => {
                    if !form.discovered_models.is_empty() {
                        let preview = form
                            .discovered_models
                            .iter()
                            .take(3)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(" · ");
                        Some(format!("auto (←→: {preview})"))
                    } else {
                        Some("auto (choose later via /model)".into())
                    }
                }
                FieldId::Account => Some("optional, e.g. alice@workstation".into()),
                FieldId::DisplayName => Some("optional display name".into()),
                FieldId::Header => Some("optional, e.g. X-User: alice".into()),
                FieldId::ContextWindow => Some("optional, e.g. 131072".into()),
                FieldId::MaxTokens => Some("optional, e.g. 8192".into()),
                FieldId::ExtraBody => Some("optional JSON object".into()),
                _ => None,
            };

            let cursor_col = if display_value.is_empty() {
                if let Some(ph) = placeholder {
                    spans.push(Span {
                        text: clip(&ph, value_w),
                        face: Face::MUTED,
                    });
                }
                focused.then_some(prefix_w)
            } else {
                let clipped = clip(&display_value, value_w);
                spans.push(Span {
                    text: clipped.clone(),
                    face: if focused { Face::TEXT } else { Face::HIGHLIGHT },
                });
                // Inline status hint for EnvVar or ApiKey
                if field == FieldId::EnvVar {
                    let hint = if ProviderFormState::env_var_is_set(raw) {
                        "  ✓ set"
                    } else {
                        "  (not set in shell)"
                    };
                    let rem = value_w.saturating_sub(clipped.width());
                    if rem >= hint.width() {
                        spans.push(Span {
                            text: hint.into(),
                            face: if ProviderFormState::env_var_is_set(raw) {
                                Face::HIGHLIGHT
                            } else {
                                Face::MUTED
                            },
                        });
                    }
                } else if field == FieldId::ApiKey && !form.profile().is_custom {
                    let hint = if form.reveal_secret {
                        "  (Ctrl+R hide)"
                    } else {
                        "  (Ctrl+R show)"
                    };
                    let rem = value_w.saturating_sub(clipped.width());
                    if rem >= hint.width() {
                        spans.push(Span {
                            text: hint.into(),
                            face: Face::MUTED,
                        });
                    }
                }
                focused.then(|| {
                    let offset_w = if is_secret {
                        clipped.width()
                    } else {
                        let byte_idx = char_to_byte_idx(raw, form.cursor_char);
                        raw[..byte_idx].width().min(value_w)
                    };
                    prefix_w + offset_w
                })
            };
            (spans, cursor_col)
        }
    }
}

fn build_preview_lines(form: &ProviderFormState, width: usize) -> Vec<Vec<Span>> {
    if width < 16 {
        return Vec::new();
    }
    let p = form.profile();
    let val_w = width.saturating_sub(11);
    let mut lines = Vec::new();

    let kv = |k: &str, v: String, face: Face| -> Vec<Span> {
        vec![
            Span {
                text: format!(" {k:<9}"),
                face: Face::MUTED,
            },
            Span {
                text: clip(&v, val_w),
                face,
            },
        ]
    };

    lines.push(vec![Span {
        text: clip(" Live Preview", width),
        face: Face::HEADING,
    }]);
    lines.push(kv("ID", form.effective_id(), Face::HIGHLIGHT));

    let url = form.effective_base_url();
    let endpoint_preview = if url.is_empty() {
        "(enter Base URL)".into()
    } else {
        url
    };
    lines.push(kv("Base URL", endpoint_preview, Face::TEXT));

    let auth_summary = match form.auth_mode {
        FormAuthMode::Optional => "optional (no key)".into(),
        FormAuthMode::ApiKey => {
            if !form.api_key.trim().is_empty() {
                "api_key -> credentials.json".into()
            } else if form.editing {
                "api_key (unchanged)".into()
            } else {
                "api_key (required)".into()
            }
        }
        FormAuthMode::EnvVar => {
            let env = form.env_var.trim();
            if env.is_empty() {
                "env (enter var name)".into()
            } else if ProviderFormState::env_var_is_set(env) {
                format!("${env} ✓")
            } else {
                format!("${env} (not set)")
            }
        }
    };
    lines.push(kv("Auth", auth_summary, Face::TEXT));
    lines.push(kv(
        "Dialect",
        format!("{} · {}", p.dialect_hint, p.timeout_hint),
        Face::MUTED,
    ));

    let (status_text, status_face) = match &form.probe {
        ProbeStatus::Idle => ("press Ctrl+T to test".into(), Face::MUTED),
        ProbeStatus::Testing => ("testing connection…".into(), Face::ACCENT),
        ProbeStatus::Ok {
            latency_ms, models, ..
        } => (
            format!("✓ OK ({latency_ms}ms · {} model(s))", models.len()),
            Face::HIGHLIGHT_BOLD,
        ),
        ProbeStatus::Failed(err) => (format!("✗ {err}"), Face::DANGER_BOLD),
    };
    lines.push(kv("Status", status_text, status_face));

    if let Some(notice) = &form.auto_v1_notice {
        lines.push(vec![Span {
            text: clip(&format!(" {notice}"), width),
            face: Face::ACCENT,
        }]);
    }
    if !form.discovered_models.is_empty() {
        for m in form.discovered_models.iter().take(3) {
            lines.push(vec![Span {
                text: clip(&format!("   • {m}"), width),
                face: Face::MUTED,
            }]);
        }
        if form.discovered_models.len() > 3 {
            lines.push(vec![Span {
                text: clip(
                    &format!(
                        "   +{} more (pick via /model)",
                        form.discovered_models.len() - 3
                    ),
                    width,
                ),
                face: Face::MUTED,
            }]);
        }
    }
    lines
}

fn build_footer_row(form: &ProviderFormState, width: usize) -> Vec<Span> {
    if form.saving {
        return vec![Span {
            text: clip(" Saving provider…", width),
            face: Face::ACCENT_BOLD,
        }];
    }
    if let Some(err) = &form.validation_error {
        return vec![Span {
            text: clip(&format!(" ✗ {err}"), width),
            face: Face::DANGER_BOLD,
        }];
    }
    let status_chip = match &form.probe {
        ProbeStatus::Idle => None,
        ProbeStatus::Testing => Some(("testing…".into(), Face::ACCENT)),
        ProbeStatus::Ok {
            latency_ms, models, ..
        } => Some((
            format!("✓ {latency_ms}ms ({} models)", models.len()),
            Face::HIGHLIGHT,
        )),
        ProbeStatus::Failed(err) => Some((format!("✗ {err}"), Face::DANGER_BOLD)),
    };
    let mut spans = vec![
        Span {
            text: " [Ctrl+T Test]  ".into(),
            face: Face::ACCENT,
        },
        Span {
            text: "[Ctrl+S Save]  ".into(),
            face: Face::HIGHLIGHT_BOLD,
        },
        Span {
            text: "[Esc Cancel]".into(),
            face: Face::MUTED,
        },
    ];
    if let Some((text, face)) = status_chip {
        let used: usize = spans.iter().map(|s| s.text.width()).sum();
        let rem = width.saturating_sub(used + 3);
        if rem > 4 {
            spans.push(Span {
                text: " · ".into(),
                face: Face::MUTED,
            });
            spans.push(Span {
                text: clip(&text, rem),
                face,
            });
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    #[test]
    fn cloud_profile_shows_minimal_fields_and_custom_shows_url_id_auth() {
        let mut form = ProviderFormState::new_add();
        assert_eq!(form.profile().id, "openai");
        assert_eq!(
            form.visible_fields(),
            vec![FieldId::Profile, FieldId::ApiKey, FieldId::CustomizeToggle]
        );

        // Switch to Claude, Gemini, DeepSeek, OpenRouter, then Custom
        for expected in ["claude", "gemini", "deepseek", "openrouter", "custom"] {
            form.handle_key(key(KeyCode::Right));
            assert_eq!(form.profile().id, expected);
        }
        assert_eq!(
            form.visible_fields(),
            vec![
                FieldId::Profile,
                FieldId::BaseUrl,
                FieldId::Id,
                FieldId::AuthMode,
                FieldId::CustomizeToggle,
            ]
        );
    }

    #[test]
    fn openai_paste_key_and_save_builds_upsert_without_auto_switch() {
        let mut form = ProviderFormState::new_add();
        form.handle_paste("  sk-test-1234567890  \n");
        assert_eq!(form.api_key, "sk-test-1234567890");
        assert_eq!(mask_secret(&form.api_key), "sk-••••••••7890");

        let FormAction::Save(payload) = form.handle_key(ctrl('s')) else {
            panic!("expected Save action");
        };
        assert_eq!(payload.provider_id, "openai");
        assert!(!payload.upsert_provider.set_active);
        let prov = payload.upsert_provider.provider.unwrap();
        assert_eq!(prov.id, "openai");
        let Some(pb::provider_spec::Config::OpenaiCompat(cfg)) = prov.config else {
            panic!("expected openai_compat config");
        };
        assert_eq!(cfg.base_url, "https://api.openai.com/v1");
        assert_eq!(cfg.preset.as_deref(), Some("openai"));
        assert_eq!(
            payload
                .upsert_provider
                .initial_credentials
                .unwrap()
                .api_key
                .as_deref(),
            Some("sk-test-1234567890")
        );
    }

    #[test]
    fn custom_strata_auto_probes_on_leaving_base_url_and_normalizes_url() {
        let mut form = ProviderFormState::new_add();
        // Select Custom (last profile)
        form.handle_key(key(KeyCode::Left));
        assert_eq!(form.profile().id, "custom");

        // Move to Base URL and paste a full chat completions URL
        form.handle_key(key(KeyCode::Down));
        assert_eq!(form.focused, FieldId::BaseUrl);
        form.handle_paste("http://localhost:8080/v1/chat/completions");
        assert_eq!(form.base_url, "http://localhost:8080/v1");

        // Leaving Base URL triggers automatic Probe
        let FormAction::Probe {
            seq,
            fallback_v1_url,
            ..
        } = form.handle_key(key(KeyCode::Down))
        else {
            panic!("expected auto Probe on leaving BaseUrl");
        };
        assert_eq!(seq, 1);
        assert!(fallback_v1_url.is_none());
        assert_eq!(form.focused, FieldId::Id);

        // Type custom ID "strata" and save
        form.handle_paste("strata");
        let FormAction::Save(payload) = form.handle_key(ctrl('s')) else {
            panic!("expected Save");
        };
        assert_eq!(payload.provider_id, "strata");
        assert!(payload.extra_account.is_none());
    }

    #[test]
    fn url_without_v1_produces_v1_fallback_probe_and_applies_correction() {
        let mut form = ProviderFormState::new_add();
        form.handle_key(key(KeyCode::Left)); // Custom
        form.handle_key(key(KeyCode::Down)); // BaseUrl
        form.handle_paste("http://localhost:8080");
        let FormAction::Probe {
            seq,
            fallback_v1_url,
            ..
        } = form.handle_key(ctrl('t'))
        else {
            panic!("expected Probe");
        };
        assert_eq!(fallback_v1_url.as_deref(), Some("http://localhost:8080/v1"));
        form.apply_probe_result(
            seq,
            true,
            12,
            vec!["qwen3".into()],
            "ok".into(),
            Some("http://localhost:8080/v1".into()),
        );
        assert_eq!(form.base_url, "http://localhost:8080/v1");
        assert_eq!(form.discovered_models, vec!["qwen3".to_owned()]);
    }

    #[test]
    fn tab_on_cloud_api_key_toggles_env_var_mode() {
        let mut form = ProviderFormState::new_add();
        form.handle_key(key(KeyCode::Down)); // ApiKey
        assert_eq!(form.focused, FieldId::ApiKey);
        assert_eq!(form.auth_mode, FormAuthMode::ApiKey);

        form.handle_key(key(KeyCode::Tab));
        assert_eq!(form.focused, FieldId::EnvVar);
        assert_eq!(form.auth_mode, FormAuthMode::EnvVar);
        assert_eq!(form.env_var, "OPENAI_API_KEY");
    }

    #[test]
    fn customize_account_generates_extra_account_upsert() {
        let mut form = ProviderFormState::new_add();
        form.handle_key(key(KeyCode::Left)); // Custom
        form.base_url = "http://localhost:8080/v1".into();
        form.id = "strata".into();
        form.account_identity = "alice@workstation".into();

        let FormAction::Save(payload) = form.handle_key(ctrl('s')) else {
            panic!("expected Save");
        };
        let extra = payload.extra_account.expect("expected extra account");
        assert_eq!(extra.provider, "strata");
        assert_eq!(extra.identity.as_deref(), Some("alice@workstation"));
        assert_eq!(extra.label.as_deref(), Some("alice"));
        assert!(!extra.set_active);
    }
}
