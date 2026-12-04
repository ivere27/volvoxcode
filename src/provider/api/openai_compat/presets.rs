//! Built-in presets for `OpenAiCompatProvider` (1-level `Preset -> Instance` inheritance).

use crate::{
    domain::AuthMode,
    provider::manifest::{OpenAiCompatConfig, OpenAiCompatDialect},
};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct ResolvedDialect {
    pub system_role: String,
    pub max_tokens_field: String,
    pub send_stream_options: bool,
    pub reasoning_fields: Vec<String>,
    pub reasoning_history_mode: String,
    pub thinking_param_mode: String,
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Default for ResolvedDialect {
    fn default() -> Self {
        Self {
            system_role: "system".into(),
            max_tokens_field: "max_tokens".into(),
            send_stream_options: true,
            reasoning_fields: vec!["reasoning_content".into(), "reasoning".into()],
            reasoning_history_mode: "omit".into(),
            thinking_param_mode: "none".into(),
            extra_body: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PresetDefaults {
    pub name: &'static str,
    pub default_base_url: Option<&'static str>,
    pub auth_mode: AuthMode,
    pub default_api_key_env: Option<&'static str>,
    pub default_model: Option<&'static str>,
    pub first_byte_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub headers: BTreeMap<String, String>,
    pub dialect: ResolvedDialect,
    pub supports_reasoning: bool,
}

pub fn preset_default_base_url(preset: &str) -> Option<&'static str> {
    preset_defaults(preset).and_then(|p| p.default_base_url)
}

pub fn preset_defaults(preset: &str) -> Option<PresetDefaults> {
    match preset.trim().to_ascii_lowercase().as_str() {
        "local" => Some(PresetDefaults {
            name: "local",
            default_base_url: None,
            auth_mode: AuthMode::Optional,
            default_api_key_env: None,
            default_model: None,
            first_byte_timeout_secs: 300,
            connect_timeout_secs: 10,
            headers: BTreeMap::new(),
            dialect: ResolvedDialect {
                system_role: "system".into(),
                max_tokens_field: "max_tokens".into(),
                send_stream_options: true,
                reasoning_fields: vec!["reasoning_content".into(), "reasoning".into()],
                reasoning_history_mode: "omit".into(),
                thinking_param_mode: "none".into(),
                extra_body: None,
            },
            supports_reasoning: true,
        }),
        "deepseek" => Some(PresetDefaults {
            name: "deepseek",
            default_base_url: Some("https://api.deepseek.com/v1"),
            auth_mode: AuthMode::ApiKey,
            default_api_key_env: Some("DEEPSEEK_API_KEY"),
            default_model: Some("deepseek-chat"),
            first_byte_timeout_secs: 120,
            connect_timeout_secs: 10,
            headers: BTreeMap::new(),
            dialect: ResolvedDialect {
                system_role: "system".into(),
                max_tokens_field: "max_tokens".into(),
                send_stream_options: true,
                reasoning_fields: vec!["reasoning_content".into()],
                reasoning_history_mode: "same_turn".into(),
                thinking_param_mode: "deepseek_thinking".into(),
                extra_body: None,
            },
            supports_reasoning: true,
        }),
        "openai" => Some(PresetDefaults {
            name: "openai",
            default_base_url: Some("https://api.openai.com/v1"),
            auth_mode: AuthMode::ApiKey,
            default_api_key_env: Some("OPENAI_API_KEY"),
            default_model: Some("gpt-4o"),
            first_byte_timeout_secs: 120,
            connect_timeout_secs: 10,
            headers: BTreeMap::new(),
            dialect: ResolvedDialect {
                system_role: "developer".into(),
                max_tokens_field: "max_completion_tokens".into(),
                send_stream_options: true,
                reasoning_fields: vec!["reasoning_content".into(), "reasoning".into()],
                reasoning_history_mode: "omit".into(),
                thinking_param_mode: "reasoning_effort".into(),
                extra_body: None,
            },
            supports_reasoning: true,
        }),
        "openrouter" => {
            let mut headers = BTreeMap::new();
            headers.insert(
                "HTTP-Referer".into(),
                "https://github.com/ivere27/volvoxcode".into(),
            );
            headers.insert("X-Title".into(), "volvoxcode".into());
            Some(PresetDefaults {
                name: "openrouter",
                default_base_url: Some("https://openrouter.ai/api/v1"),
                auth_mode: AuthMode::ApiKey,
                default_api_key_env: Some("OPENROUTER_API_KEY"),
                default_model: Some("openai/gpt-4o-mini"),
                first_byte_timeout_secs: 120,
                connect_timeout_secs: 10,
                headers,
                dialect: ResolvedDialect {
                    system_role: "system".into(),
                    max_tokens_field: "max_tokens".into(),
                    send_stream_options: true,
                    reasoning_fields: vec!["reasoning".into(), "reasoning_content".into()],
                    reasoning_history_mode: "omit".into(),
                    thinking_param_mode: "reasoning_effort".into(),
                    extra_body: None,
                },
                supports_reasoning: true,
            })
        }
        _ => None,
    }
}

pub fn resolve_dialect(
    preset: Option<&str>,
    override_dialect: Option<&OpenAiCompatDialect>,
) -> ResolvedDialect {
    let mut d = preset
        .and_then(preset_defaults)
        .map(|p| p.dialect)
        .unwrap_or_default();
    if let Some(ov) = override_dialect {
        if !ov.system_role.trim().is_empty() {
            d.system_role = ov.system_role.trim().to_owned();
        }
        if !ov.max_tokens_field.trim().is_empty() {
            d.max_tokens_field = ov.max_tokens_field.trim().to_owned();
        }
        if let Some(send) = ov.send_stream_options {
            d.send_stream_options = send;
        }
        if !ov.reasoning_fields.is_empty() {
            d.reasoning_fields = ov
                .reasoning_fields
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if !ov.reasoning_history_mode.trim().is_empty() {
            d.reasoning_history_mode = ov.reasoning_history_mode.trim().to_owned();
        }
        if !ov.thinking_param_mode.trim().is_empty() {
            d.thinking_param_mode = ov.thinking_param_mode.trim().to_owned();
        }
        if let Some(raw) = ov
            .extra_body_json
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(raw) {
                d.extra_body = Some(map);
            }
        }
    }
    d
}

pub fn resolve_auth_mode(cfg: &OpenAiCompatConfig) -> AuthMode {
    if cfg.auth_mode != AuthMode::Unspecified {
        return cfg.auth_mode;
    }
    if let Some(preset) = cfg.preset.as_deref().and_then(preset_defaults) {
        return preset.auth_mode;
    }
    if cfg
        .default_api_key_env
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        AuthMode::ApiKey
    } else {
        AuthMode::Optional
    }
}
