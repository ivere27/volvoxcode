//! Pure JSON serialization and model parsing for Anthropic Messages API.

use crate::{
    domain::*,
    provider::{
        api::{is_text_mime, load_artifact},
        ProviderCapabilities,
    },
    store::Store,
};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u64 = 8192;

pub fn parse_models_response(body: &Value) -> Vec<String> {
    let Some(arr) = body.get("data").and_then(Value::as_array) else {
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

fn encode_artifact_block(
    store: Option<&Store>,
    account_id: &str,
    artifact_id: &str,
    caps: &ProviderCapabilities,
) -> Result<Value> {
    let (artifact, bytes) = load_artifact(store, account_id, artifact_id)?;
    let mime = artifact.mime.trim();
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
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
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": mime,
                "data": b64,
            }
        }));
    }
    if lower == "application/pdf" {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok(json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": b64,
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

fn push_merged_message(messages: &mut Vec<Value>, role: &str, mut content: Vec<Value>) {
    if content.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                arr.append(&mut content);
                return;
            }
        }
    }
    messages.push(json!({
        "role": role,
        "content": content,
    }));
}

fn normalize_tool_input(val: &Value) -> Value {
    match val {
        Value::Object(_) => val.clone(),
        Value::Null => json!({}),
        other => json!({"value": other}),
    }
}

fn normalize_input_schema(val: &Value) -> Value {
    match val {
        Value::Object(map) if !map.is_empty() => {
            let mut cloned = map.clone();
            if !cloned.contains_key("type") {
                cloned.insert("type".into(), json!("object"));
            }
            Value::Object(cloned)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

fn parse_thinking_budget(raw: &str) -> Option<u64> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || matches!(lower.as_str(), "none" | "off" | "disabled" | "false" | "0") {
        return None;
    }
    if let Ok(n) = lower.parse::<u64>() {
        return Some(n.max(1024));
    }
    match lower.as_str() {
        "low" | "minimal" => Some(2048),
        "medium" | "default" => Some(4096),
        "high" | "extra" | "max" | "enabled" | "on" | "true" => Some(8192),
        _ => Some(4096),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_messages_body(
    store: Option<&Store>,
    account_id: &str,
    model: &str,
    session: &Session,
    request: &TurnRequest,
    default_max_tokens: Option<u32>,
    extra_body: Option<&Map<String, Value>>,
    caps: &ProviderCapabilities,
) -> Result<Value> {
    let mut combined: Vec<&Message> =
        Vec::with_capacity(session.history.len() + request.messages.len());
    combined.extend(session.history.iter());
    combined.extend(request.messages.iter());

    let mut system_parts: Vec<String> = Vec::new();
    let mut messages_json: Vec<Value> = Vec::new();
    let mut seen_artifacts: HashSet<String> = HashSet::new();

    let total_msgs = combined.len();
    for (idx, msg) in combined.into_iter().enumerate() {
        let is_last_msg = idx + 1 == total_msgs;
        match msg.role {
            Role::System | Role::Developer => {
                for block in &msg.blocks {
                    if let Block::Text { text } = block {
                        if !text.is_empty() {
                            system_parts.push(text.clone());
                        }
                    }
                }
            }
            Role::User => {
                let mut blocks: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            if !text.is_empty() {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                        }
                        Block::Artifact { artifact_id } => {
                            if seen_artifacts.insert(artifact_id.clone()) {
                                blocks.push(encode_artifact_block(
                                    store,
                                    account_id,
                                    artifact_id,
                                    caps,
                                )?);
                            }
                        }
                        Block::ToolResult { call_id, content } => {
                            blocks.push(json!({
                                "type": "tool_result",
                                "tool_use_id": call_id,
                                "content": content,
                            }));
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
                            blocks.push(encode_artifact_block(
                                store,
                                account_id,
                                artifact_id,
                                caps,
                            )?);
                        }
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": ""}));
                }
                push_merged_message(&mut messages_json, "user", blocks);
            }
            Role::Assistant => {
                let mut blocks: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            if !text.is_empty() {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                        }
                        Block::ToolCall { call } => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.name,
                                "input": normalize_tool_input(&call.arguments),
                            }));
                        }
                        Block::Thought { thought } => match thought {
                            ThoughtBlock::Plain {
                                text,
                                signature: Some(sig),
                            } if !sig.is_empty() => {
                                blocks.push(json!({
                                    "type": "thinking",
                                    "thinking": text,
                                    "signature": sig,
                                }));
                            }
                            ThoughtBlock::Redacted { data } if !data.is_empty() => {
                                blocks.push(json!({
                                    "type": "redacted_thinking",
                                    "data": data,
                                }));
                            }
                            ThoughtBlock::Plain { .. } | ThoughtBlock::Redacted { .. } => {}
                        },
                        Block::ToolResult { .. } | Block::Artifact { .. } => {}
                    }
                }
                if !blocks.is_empty() {
                    push_merged_message(&mut messages_json, "assistant", blocks);
                }
            }
            Role::Tool => {
                let mut blocks: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::ToolResult { call_id, content } => {
                            blocks.push(json!({
                                "type": "tool_result",
                                "tool_use_id": call_id,
                                "content": content,
                            }));
                        }
                        Block::Text { text } if !text.is_empty() => {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                        _ => {}
                    }
                }
                if !blocks.is_empty() {
                    push_merged_message(&mut messages_json, "user", blocks);
                }
            }
        }
    }

    let mut trailing_blocks: Vec<Value> = Vec::new();
    for artifact_id in request
        .artifacts
        .iter()
        .chain(request.ephemeral_artifacts.iter())
    {
        if seen_artifacts.insert(artifact_id.clone()) {
            trailing_blocks.push(encode_artifact_block(store, account_id, artifact_id, caps)?);
        }
    }
    if !trailing_blocks.is_empty() {
        push_merged_message(&mut messages_json, "user", trailing_blocks);
    }

    let mut max_tokens = request
        .output_token_hint
        .or_else(|| default_max_tokens.map(u64::from))
        .unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);

    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("stream".into(), json!(true));
    if !system_parts.is_empty() {
        body.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    body.insert("messages".into(), Value::Array(messages_json));

    if let Some(budget) = request.thinking.as_deref().and_then(parse_thinking_budget) {
        if max_tokens <= budget {
            max_tokens = budget.saturating_add(2048);
        }
        body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": budget}),
        );
    }
    body.insert("max_tokens".into(), json!(max_tokens));

    if !request.tools.is_empty() {
        let tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": normalize_input_schema(&t.parameters),
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools_json));
        let mut tool_choice = match &request.tool_choice {
            ToolChoice::Auto => Some(json!({"type": "auto"})),
            ToolChoice::Required => Some(json!({"type": "any"})),
            ToolChoice::None => Some(json!({"type": "none"})),
            ToolChoice::Function { name } => Some(json!({"type": "tool", "name": name})),
            ToolChoice::Unspecified | ToolChoice::Unsupported(_) => {
                if !request.parallel_tool_calls {
                    Some(json!({"type": "auto"}))
                } else {
                    None
                }
            }
        };
        if let Some(Value::Object(ref mut map)) = tool_choice {
            if !request.parallel_tool_calls
                && map.get("type").and_then(Value::as_str) != Some("none")
            {
                map.insert("disable_parallel_tool_use".into(), json!(true));
            }
        }
        if let Some(tc) = tool_choice {
            body.insert("tool_choice".into(), tc);
        }
    }

    if let Some(extra) = extra_body {
        for (k, v) in extra {
            if matches!(
                k.as_str(),
                "model" | "messages" | "stream" | "tools" | "tool_choice" | "system"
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
        body.insert("stop_sequences".into(), json!(request.stop));
    }
    if request.response_format.is_some() {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "prepare",
            "Anthropic Messages API does not support OpenAI response_format directly",
        ));
    }

    Ok(Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_session() -> Session {
        Session {
            id: "s1".into(),
            provider: "claude".into(),
            account_id: "claude".into(),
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
        }
    }

    #[test]
    fn extracts_system_merges_tool_results_and_maps_tools() {
        let mut session = empty_session();
        session.history = vec![
            Message {
                role: Role::System,
                blocks: vec![Block::Text {
                    text: "You are helpful.".into(),
                }],
            },
            Message::user("read a.rs"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Thought {
                        thought: ThoughtBlock::plain("unsigned thinking"),
                    },
                    Block::ToolCall {
                        call: ToolCall {
                            kind: ToolKind::Function,
                            id: "toolu_1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "a.rs"}),
                        },
                    },
                ],
            },
        ];
        let mut req = TurnRequest::text("");
        req.messages = vec![
            Message {
                role: Role::Tool,
                blocks: vec![Block::ToolResult {
                    call_id: "toolu_1".into(),
                    content: "fn main() {}".into(),
                }],
            },
            Message::user("explain it"),
        ];
        req.tools = vec![ToolDefinition {
            kind: ToolKind::Function,
            name: "read_file".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        req.tool_choice = ToolChoice::Auto;
        req.temperature = Some(0.2);
        req.stop = vec!["DONE".into()];

        let body = build_messages_body(
            None,
            "claude",
            "claude-sonnet-4-5",
            &session,
            &req,
            Some(4096),
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();

        assert_eq!(body["system"], "You are helpful.");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["stop_sequences"], json!(["DONE"]));
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["tool_choice"], json!({"type": "auto"}));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["type"], "tool_use");
        assert_eq!(msgs[1]["content"][0]["id"], "toolu_1");
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(msgs[2]["content"][1]["type"], "text");
        assert_eq!(msgs[2]["content"][1]["text"], "explain it");
    }

    #[test]
    fn thinking_budget_bumps_max_tokens_when_needed() {
        let session = empty_session();
        let mut req = TurnRequest::text("solve");
        req.thinking = Some("high".into());
        let body = build_messages_body(
            None,
            "claude",
            "claude-sonnet-4-5",
            &session,
            &req,
            Some(4096),
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert!(body["max_tokens"].as_u64().unwrap() > 8192);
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
        let session = empty_session();
        let mut req = TurnRequest::text("explore");
        req.tools = vec![spawn_def];
        let body = build_messages_body(
            None,
            "claude",
            "claude-sonnet-4-5",
            &session,
            &req,
            Some(4096),
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();
        let mode = &body["tools"][0]["input_schema"]["properties"]["mode"];
        assert_eq!(mode["type"], "string");
        assert_eq!(mode["enum"], json!(["explore", "review", "verify", "edit"]));
    }
}
