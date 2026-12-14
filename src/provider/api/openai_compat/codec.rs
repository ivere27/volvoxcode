//! Pure JSON serialization, dialect adaptation, and HTTP error mapping for OpenAI-compatible APIs.

use super::presets::ResolvedDialect;
use crate::{domain::*, provider::ProviderCapabilities, store::Store};
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashSet;

pub fn parse_models_response(body: &Value) -> Vec<String> {
    let arr = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.get("models").and_then(Value::as_array));
    let Some(arr) = arr else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

pub fn map_http_status_error(status: u16, body: &str) -> ServiceError {
    let detail = extract_error_summary(body);
    let msg = if detail.is_empty() {
        format!("upstream HTTP {status}")
    } else {
        format!("upstream HTTP {status}: {detail}")
    };
    match status {
        401 | 403 => ServiceError::new(ErrorCode::AuthRequired, "http", msg),
        429 => ServiceError::new(ErrorCode::RateLimited, "http", msg),
        400 | 404 | 422 => ServiceError::new(ErrorCode::InvalidRequest, "http", msg),
        500 | 502 | 503 | 504 => ServiceError::new(ErrorCode::TransportDisconnected, "http", msg),
        400..=499 => ServiceError::new(ErrorCode::InvalidRequest, "http", msg),
        _ => ServiceError::new(ErrorCode::TransportDisconnected, "http", msg),
    }
}

fn extract_error_summary(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
        {
            return truncate_chars(msg.trim(), 320);
        }
        if let Some(msg) = val.get("message").and_then(Value::as_str) {
            return truncate_chars(msg.trim(), 320);
        }
    }
    truncate_chars(trimmed, 320)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push_str("...");
        out
    }
}

fn is_text_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/sql"
                | "application/x-sh"
        )
}

fn encode_artifact_part(
    store: Option<&Store>,
    account_id: &str,
    artifact_id: &str,
    caps: &ProviderCapabilities,
) -> Result<Value> {
    let store = store.ok_or_else(|| {
        ServiceError::new(
            ErrorCode::StorageFailure,
            "artifact",
            "artifact encoding requires persistent store context",
        )
    })?;
    let (artifact, bytes) = store.artifact_bytes(account_id, artifact_id)?;
    let mime = artifact.mime.trim();
    if mime.to_ascii_lowercase().starts_with("image/") {
        if !caps.vision {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "artifact",
                format!(
                    "provider does not support vision/image artifact '{}'",
                    artifact.name
                ),
            ));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok(json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{mime};base64,{b64}")
            }
        }));
    }
    if is_text_mime(mime) || std::str::from_utf8(&bytes).is_ok() {
        let text = String::from_utf8_lossy(&bytes);
        return Ok(json!({
            "type": "text",
            "text": format!("--- File: {} ({}) ---\n{}", artifact.name, artifact.mime, text)
        }));
    }
    Err(ServiceError::new(
        ErrorCode::UnsupportedCapability,
        "artifact",
        format!(
            "unsupported binary artifact '{}' ({})",
            artifact.name, artifact.mime
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn build_chat_completion_body(
    store: Option<&Store>,
    account_id: &str,
    model: &str,
    session: &Session,
    request: &TurnRequest,
    dialect: &ResolvedDialect,
    default_max_tokens: Option<u32>,
    user_field: Option<&str>,
    caps: &ProviderCapabilities,
) -> Result<Value> {
    let mut combined: Vec<&Message> =
        Vec::with_capacity(session.history.len() + request.messages.len());
    combined.extend(session.history.iter());
    combined.extend(request.messages.iter());

    let last_user_idx = combined.iter().rposition(|m| matches!(m.role, Role::User));

    let mut seen_artifacts: HashSet<String> = HashSet::new();
    let mut messages_json: Vec<Value> = Vec::with_capacity(combined.len());

    let total_msgs = combined.len();
    for (idx, msg) in combined.into_iter().enumerate() {
        let is_last_msg = idx + 1 == total_msgs;
        let in_current_user_turn = last_user_idx.is_some_and(|u| idx > u);
        let include_reasoning =
            dialect.reasoning_history_mode == "same_turn" && in_current_user_turn;

        match msg.role {
            Role::System | Role::Developer => {
                let role_str = match msg.role {
                    Role::Developer if dialect.system_role == "developer" => "developer",
                    _ => "system",
                };
                let text = collect_plain_text(&msg.blocks);
                messages_json.push(json!({
                    "role": role_str,
                    "content": text,
                }));
            }
            Role::User => {
                let mut text_parts = Vec::new();
                let mut extra_parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => text_parts.push(text.clone()),
                        Block::Artifact { artifact_id } => {
                            if seen_artifacts.insert(artifact_id.clone()) {
                                extra_parts.push(encode_artifact_part(
                                    store,
                                    account_id,
                                    artifact_id,
                                    caps,
                                )?);
                            }
                        }
                        Block::ToolResult { call_id, content } => {
                            text_parts.push(format!("[tool_result:{call_id}]\n{content}"));
                        }
                        Block::ToolCall { .. } | Block::Thought { .. } => {}
                    }
                }
                if is_last_msg {
                    for artifact_id in request
                        .artifacts
                        .iter()
                        .chain(request.ephemeral_artifacts.iter())
                    {
                        if seen_artifacts.insert(artifact_id.clone()) {
                            extra_parts.push(encode_artifact_part(
                                store,
                                account_id,
                                artifact_id,
                                caps,
                            )?);
                        }
                    }
                }
                let joined_text = text_parts.join("\n");
                if extra_parts.is_empty() {
                    messages_json.push(json!({
                        "role": "user",
                        "content": joined_text,
                    }));
                } else {
                    let mut parts = Vec::new();
                    if !joined_text.is_empty() {
                        parts.push(json!({"type": "text", "text": joined_text}));
                    }
                    parts.extend(extra_parts);
                    messages_json.push(json!({
                        "role": "user",
                        "content": parts,
                    }));
                }
            }
            Role::Assistant => {
                let mut text_parts = Vec::new();
                let mut reasoning_parts = Vec::new();
                let mut tool_calls_json = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => text_parts.push(text.clone()),
                        Block::Thought { thought } if include_reasoning => {
                            if let Some(reasoning) = thought.plain_text().filter(|s| !s.is_empty())
                            {
                                reasoning_parts.push(reasoning.to_owned());
                            }
                        }
                        Block::ToolCall { call } => {
                            tool_calls_json.push(json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments.to_string(),
                                }
                            }));
                        }
                        _ => {}
                    }
                }
                let mut obj = serde_json::Map::new();
                obj.insert("role".into(), json!("assistant"));
                let content = text_parts.join("");
                if !content.is_empty() || tool_calls_json.is_empty() {
                    obj.insert("content".into(), json!(content));
                } else {
                    obj.insert("content".into(), Value::Null);
                }
                if !reasoning_parts.is_empty() {
                    obj.insert("reasoning_content".into(), json!(reasoning_parts.join("")));
                }
                if !tool_calls_json.is_empty() {
                    obj.insert("tool_calls".into(), Value::Array(tool_calls_json));
                }
                messages_json.push(Value::Object(obj));
            }
            Role::Tool => {
                let mut emitted_tool_msg = false;
                for block in &msg.blocks {
                    if let Block::ToolResult { call_id, content } = block {
                        emitted_tool_msg = true;
                        messages_json.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": content,
                        }));
                    }
                }
                if !emitted_tool_msg {
                    let text = collect_plain_text(&msg.blocks);
                    messages_json.push(json!({
                        "role": "tool",
                        "tool_call_id": "",
                        "content": text,
                    }));
                }
            }
        }
    }

    let mut trailing_parts: Vec<Value> = Vec::new();
    for artifact_id in request
        .artifacts
        .iter()
        .chain(request.ephemeral_artifacts.iter())
    {
        if seen_artifacts.insert(artifact_id.clone()) {
            trailing_parts.push(encode_artifact_part(store, account_id, artifact_id, caps)?);
        }
    }
    if !trailing_parts.is_empty() {
        messages_json.push(json!({
            "role": "user",
            "content": trailing_parts,
        }));
    }

    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(model));
    body.insert("messages".into(), Value::Array(messages_json));
    body.insert("stream".into(), json!(true));
    if dialect.send_stream_options {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(max_tok) = request
        .output_token_hint
        .or_else(|| default_max_tokens.map(u64::from))
    {
        let field = if dialect.max_tokens_field.is_empty() {
            "max_tokens"
        } else {
            dialect.max_tokens_field.as_str()
        };
        body.insert(field.into(), json!(max_tok));
    }
    if let Some(thinking) = request
        .thinking
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match dialect.thinking_param_mode.as_str() {
            "reasoning_effort" => {
                body.insert("reasoning_effort".into(), json!(thinking));
            }
            "deepseek_thinking" => {
                let enabled = !matches!(
                    thinking.to_ascii_lowercase().as_str(),
                    "none" | "off" | "disabled" | "false" | "0"
                );
                body.insert(
                    "thinking".into(),
                    json!({"type": if enabled { "enabled" } else { "disabled" }}),
                );
            }
            _ => {}
        }
    }
    if !request.tools.is_empty() {
        let tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools_json));
        if request.tool_choice != ToolChoice::Unspecified {
            body.insert("tool_choice".into(), request.tool_choice.to_wire_value());
        }
        if request.tool_choice != ToolChoice::None {
            body.insert(
                "parallel_tool_calls".into(),
                json!(request.parallel_tool_calls),
            );
        }
    }
    if let Some(user) = user_field.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("user".into(), json!(user));
    }
    if let Some(extra) = &dialect.extra_body {
        for (k, v) in extra {
            if matches!(
                k.as_str(),
                "model" | "messages" | "stream" | "tools" | "tool_choice"
            ) {
                continue;
            }
            body.insert(k.clone(), v.clone());
        }
    }
    if let Some(temp) = request.temperature {
        body.insert("temperature".into(), json!(temp));
    }
    if let Some(top_p) = request.top_p {
        body.insert("top_p".into(), json!(top_p));
    }
    if !request.stop.is_empty() {
        body.insert("stop".into(), json!(request.stop));
    }
    if let Some(fmt) = &request.response_format {
        body.insert("response_format".into(), fmt.clone());
    }

    Ok(Value::Object(body))
}

fn collect_plain_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::api::openai_compat::presets::resolve_dialect;

    #[test]
    fn deepseek_same_turn_keeps_reasoning_only_in_current_user_turn() {
        let dialect = resolve_dialect(Some("deepseek"), None);
        let session = Session {
            id: "s1".into(),
            provider: "deepseek".into(),
            account_id: "deepseek".into(),
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: vec![
                Message::user("first question"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Thought {
                            thought: ThoughtBlock::plain("old thinking"),
                        },
                        Block::Text {
                            text: "first answer".into(),
                        },
                    ],
                },
                Message::user("second question"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Thought {
                            thought: ThoughtBlock::plain("current thinking"),
                        },
                        Block::ToolCall {
                            call: ToolCall {
                                kind: ToolKind::Function,
                                id: "call_1".into(),
                                name: "read_file".into(),
                                arguments: json!({"path": "a.rs"}),
                            },
                        },
                    ],
                },
            ],
            state: SessionState::Ready,
            model: Some("deepseek-reasoner".into()),
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: 0,
            reuse_scope: None,
            transport: ProviderTransport::Api,
        };
        let req = TurnRequest {
            messages: vec![Message {
                role: Role::Tool,
                blocks: vec![Block::ToolResult {
                    call_id: "call_1".into(),
                    content: "file contents".into(),
                }],
            }],
            ..TurnRequest::text("")
        };
        let body = build_chat_completion_body(
            None,
            "deepseek",
            "deepseek-reasoner",
            &session,
            &req,
            &dialect,
            None,
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert!(msgs[1].get("reasoning_content").is_none());
        assert_eq!(msgs[3]["reasoning_content"], "current thinking");
        assert_eq!(msgs[4]["role"], "tool");
        assert_eq!(msgs[4]["tool_call_id"], "call_1");
    }

    #[test]
    fn developer_role_maps_to_system_when_dialect_uses_system() {
        let dialect = resolve_dialect(Some("local"), None);
        let session = Session {
            id: "s1".into(),
            provider: "strata".into(),
            account_id: "strata".into(),
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 0,
            last_used: 0,
            reuse_scope: None,
            transport: ProviderTransport::Api,
        };
        let mut req = TurnRequest::text("hi");
        req.messages.insert(
            0,
            Message {
                role: Role::Developer,
                blocks: vec![Block::Text {
                    text: "be concise".into(),
                }],
            },
        );
        let body = build_chat_completion_body(
            None,
            "strata",
            "qwen",
            &session,
            &req,
            &dialect,
            None,
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();
        assert_eq!(body["messages"][0]["role"], "system");
    }

    #[test]
    fn serializes_spawn_agent_mode_enum_schema_cleanly() {
        let reg = crate::tools::ToolRegistry::builder()
            .with_coding_tools()
            .build();
        let spawn_def = reg
            .tool_definitions(&std::collections::BTreeMap::new())
            .into_iter()
            .find(|t| t.name == "spawn_agent")
            .expect("spawn_agent tool definition");
        let dialect = resolve_dialect(Some("openai"), None);
        let session = Session {
            id: "s1".into(),
            provider: "openai".into(),
            account_id: "openai".into(),
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: Some("gpt-5".into()),
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 0,
            last_used: 0,
            reuse_scope: None,
            transport: ProviderTransport::Api,
        };
        let mut req = TurnRequest::text("explore");
        req.tools = vec![spawn_def];
        let body = build_chat_completion_body(
            None,
            "openai",
            "gpt-5",
            &session,
            &req,
            &dialect,
            None,
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();
        let mode = &body["tools"][0]["function"]["parameters"]["properties"]["mode"];
        assert_eq!(mode["type"], "string");
        assert_eq!(mode["enum"], json!(["explore", "review", "verify", "edit"]));
    }
}
