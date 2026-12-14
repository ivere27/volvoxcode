//! Pure JSON serialization and model parsing for the Gemini REST API (`generateContent`).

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
use std::collections::{HashMap, HashSet};

pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_GEMINI_API_KEY_HEADER: &str = "x-goog-api-key";

/// Resolve the versioned API root URL for Gemini REST endpoints.
/// Accepts either a versioned base URL (`.../v1beta`, `.../v1`, `.../v1alpha`)
/// or a bare origin (`http://localhost:8045`) and appends `/v1beta` if missing.
pub fn resolve_api_root(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_GEMINI_BASE_URL.to_owned();
    }
    if trimmed.ends_with("/v1beta")
        || trimmed.ends_with("/v1")
        || trimmed.ends_with("/v1alpha")
        || trimmed.contains("/v1beta/")
        || trimmed.contains("/v1alpha/")
    {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1beta")
    }
}

pub fn normalize_model_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.strip_prefix("models/").unwrap_or(trimmed)
}

pub fn parse_models_response(body: &Value) -> Vec<String> {
    let arr = body
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| body.get("data").and_then(Value::as_array));
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut generative = Vec::new();
    let mut all = Vec::new();
    for item in arr {
        let Some(raw_id) = item
            .get("name")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(normalize_model_id)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        all.push(raw_id.to_owned());
        let supports_gen = item
            .get("supportedGenerationMethods")
            .and_then(Value::as_array)
            .map(|methods| {
                methods
                    .iter()
                    .any(|m| m.as_str() == Some("generateContent"))
            })
            .unwrap_or(true);
        if supports_gen {
            generative.push(raw_id.to_owned());
        }
    }
    if generative.is_empty() {
        all
    } else {
        generative
    }
}

fn encode_artifact_part(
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
            "inlineData": {
                "mimeType": mime,
                "data": b64,
            }
        }));
    }
    if lower == "application/pdf" || lower.starts_with("audio/") || lower.starts_with("video/") {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok(json!({
            "inlineData": {
                "mimeType": mime,
                "data": b64,
            }
        }));
    }
    if is_text_mime(mime) || std::str::from_utf8(&bytes).is_ok() {
        let text = String::from_utf8_lossy(&bytes);
        return Ok(json!({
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

fn push_merged_content(contents: &mut Vec<Value>, role: &str, mut parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("parts").and_then(Value::as_array_mut) {
                arr.append(&mut parts);
                return;
            }
        }
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn normalize_tool_args(val: &Value) -> Value {
    match val {
        Value::Object(_) => val.clone(),
        Value::Null => json!({}),
        other => json!({"value": other}),
    }
}

/// Strip JSON Schema keywords rejected by Gemini's OpenAPI-subset `Schema` proto.
fn sanitize_gemini_schema(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema"
                        | "$id"
                        | "$defs"
                        | "definitions"
                        | "additionalProperties"
                        | "default"
                        | "examples"
                ) {
                    continue;
                }
                if k == "properties" {
                    if let Value::Object(props) = v {
                        let mut clean_props = Map::new();
                        for (pk, pv) in props {
                            clean_props.insert(pk.clone(), sanitize_gemini_schema(pv));
                        }
                        out.insert(k.clone(), Value::Object(clean_props));
                        continue;
                    }
                }
                out.insert(k.clone(), sanitize_gemini_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

fn parse_thinking_config(raw: &str) -> Option<Value> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if matches!(lower.as_str(), "none" | "off" | "disabled" | "false" | "0") {
        return Some(json!({"thinkingBudget": 0}));
    }
    if let Ok(n) = lower.parse::<u64>() {
        return Some(json!({"thinkingBudget": n, "includeThoughts": true}));
    }
    let budget = match lower.as_str() {
        "low" | "minimal" => 2048u64,
        "medium" | "default" => 4096,
        "high" | "extra" | "max" | "enabled" | "on" | "true" => 8192,
        _ => 4096,
    };
    Some(json!({"thinkingBudget": budget, "includeThoughts": true}))
}

#[allow(clippy::too_many_arguments)]
pub fn build_generate_content_body(
    store: Option<&Store>,
    account_id: &str,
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

    let mut call_names: HashMap<String, String> = HashMap::new();
    for msg in &combined {
        if msg.role == Role::Assistant {
            for block in &msg.blocks {
                if let Block::ToolCall { call } = block {
                    if !call.id.is_empty() && !call.name.is_empty() {
                        call_names.insert(call.id.clone(), call.name.clone());
                    }
                }
            }
        }
    }

    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut seen_artifacts: HashSet<String> = HashSet::new();

    let total_msgs = combined.len();
    for (idx, msg) in combined.into_iter().enumerate() {
        let is_last_msg = idx + 1 == total_msgs;
        match msg.role {
            Role::System | Role::Developer => {
                for block in &msg.blocks {
                    if let Block::Text { text } = block {
                        if !text.is_empty() {
                            system_parts.push(json!({"text": text}));
                        }
                    }
                }
            }
            Role::User => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({"text": text}));
                            }
                        }
                        Block::Artifact { artifact_id } => {
                            if seen_artifacts.insert(artifact_id.clone()) {
                                parts.push(encode_artifact_part(
                                    store,
                                    account_id,
                                    artifact_id,
                                    caps,
                                )?);
                            }
                        }
                        Block::ToolResult { call_id, content } => {
                            let fn_name = call_names
                                .get(call_id)
                                .cloned()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| call_id.clone());
                            parts.push(json!({
                                "functionResponse": {
                                    "name": fn_name,
                                    "response": {"result": content},
                                }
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
                            parts.push(encode_artifact_part(store, account_id, artifact_id, caps)?);
                        }
                    }
                }
                if parts.is_empty() {
                    parts.push(json!({"text": ""}));
                }
                push_merged_content(&mut contents, "user", parts);
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({"text": text}));
                            }
                        }
                        Block::ToolCall { call } => {
                            parts.push(json!({
                                "functionCall": {
                                    "name": call.name,
                                    "args": normalize_tool_args(&call.arguments),
                                }
                            }));
                        }
                        Block::Thought { .. }
                        | Block::ToolResult { .. }
                        | Block::Artifact { .. } => {}
                    }
                }
                if !parts.is_empty() {
                    push_merged_content(&mut contents, "model", parts);
                }
            }
            Role::Tool => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::ToolResult { call_id, content } => {
                            let fn_name = call_names
                                .get(call_id)
                                .cloned()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| {
                                    if call_id.is_empty() {
                                        "tool".into()
                                    } else {
                                        call_id.clone()
                                    }
                                });
                            parts.push(json!({
                                "functionResponse": {
                                    "name": fn_name,
                                    "response": {"result": content},
                                }
                            }));
                        }
                        Block::Text { text } if !text.is_empty() => {
                            parts.push(json!({"text": text}));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    push_merged_content(&mut contents, "user", parts);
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
        push_merged_content(&mut contents, "user", trailing_parts);
    }

    let mut body = Map::new();
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }
    body.insert("contents".into(), Value::Array(contents));

    if !request.tools.is_empty() {
        let decls: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                let mut decl = Map::new();
                decl.insert("name".into(), json!(t.name));
                decl.insert("description".into(), json!(t.description));
                if t.parameters.as_object().is_some_and(|m| !m.is_empty()) {
                    decl.insert("parameters".into(), sanitize_gemini_schema(&t.parameters));
                }
                Value::Object(decl)
            })
            .collect();
        body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
        let fc_config = match &request.tool_choice {
            ToolChoice::Unspecified => None,
            ToolChoice::Auto => Some(json!({"mode": "AUTO"})),
            ToolChoice::Required => Some(json!({"mode": "ANY"})),
            ToolChoice::None => Some(json!({"mode": "NONE"})),
            ToolChoice::Function { name } => Some(json!({
                "mode": "ANY",
                "allowedFunctionNames": [name],
            })),
            ToolChoice::Unsupported(_) => None,
        };
        if let Some(cfg) = fc_config {
            body.insert("toolConfig".into(), json!({"functionCallingConfig": cfg}));
        }
    }

    let mut gen_cfg = Map::new();
    if let Some(max_tok) = request
        .output_token_hint
        .or_else(|| default_max_tokens.map(u64::from))
    {
        gen_cfg.insert("maxOutputTokens".into(), json!(max_tok));
    }
    if let Some(temp) = request.temperature {
        gen_cfg.insert("temperature".into(), json!(temp));
    }
    if let Some(top_p) = request.top_p {
        gen_cfg.insert("topP".into(), json!(top_p));
    }
    if !request.stop.is_empty() {
        gen_cfg.insert("stopSequences".into(), json!(request.stop));
    }
    if let Some(thinking) = request.thinking.as_deref().and_then(parse_thinking_config) {
        gen_cfg.insert("thinkingConfig".into(), thinking);
    }
    if let Some(fmt) = &request.response_format {
        match fmt.get("type").and_then(Value::as_str) {
            Some("json_object") => {
                gen_cfg.insert("responseMimeType".into(), json!("application/json"));
            }
            Some("json_schema") => {
                gen_cfg.insert("responseMimeType".into(), json!("application/json"));
                if let Some(schema) = fmt
                    .get("json_schema")
                    .and_then(|js| js.get("schema"))
                    .filter(|s| s.is_object())
                {
                    gen_cfg.insert("responseSchema".into(), sanitize_gemini_schema(schema));
                }
            }
            Some("text") => {}
            _ => {
                gen_cfg.insert("responseMimeType".into(), json!("application/json"));
            }
        }
    }
    if !gen_cfg.is_empty() {
        body.insert("generationConfig".into(), Value::Object(gen_cfg));
    }

    if let Some(extra) = extra_body {
        for (k, v) in extra {
            if matches!(k.as_str(), "contents" | "tools" | "systemInstruction") {
                continue;
            }
            body.insert(k.clone(), v.clone());
        }
    }

    Ok(Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_session() -> Session {
        Session {
            id: "s1".into(),
            provider: "gemini".into(),
            account_id: "gemini".into(),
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
    fn resolves_api_root_and_filters_generative_models() {
        assert_eq!(
            resolve_api_root("http://localhost:8045"),
            "http://localhost:8045/v1beta"
        );
        assert_eq!(
            resolve_api_root("https://generativelanguage.googleapis.com/v1beta/"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        let parsed = parse_models_response(&json!({
            "models": [
                {"name": "models/gemini-2.5-pro", "supportedGenerationMethods": ["generateContent", "countTokens"]},
                {"name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"]}
            ]
        }));
        assert_eq!(parsed, vec!["gemini-2.5-pro".to_owned()]);
    }

    #[test]
    fn builds_system_tools_function_response_and_generation_config() {
        let mut session = empty_session();
        session.history = vec![
            Message {
                role: Role::System,
                blocks: vec![Block::Text {
                    text: "Be concise.".into(),
                }],
            },
            Message::user("check a.rs"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall {
                    call: ToolCall {
                        kind: ToolKind::Function,
                        id: "call_1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "a.rs"}),
                    },
                }],
            },
        ];
        let mut req = TurnRequest::text("");
        req.messages = vec![Message {
            role: Role::Tool,
            blocks: vec![Block::ToolResult {
                call_id: "call_1".into(),
                content: "fn main() {}".into(),
            }],
        }];
        req.tools = vec![ToolDefinition {
            kind: ToolKind::Function,
            name: "read_file".into(),
            description: "Read file".into(),
            parameters: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "additionalProperties": false,
                "properties": {"path": {"type": "string"}}
            }),
        }];
        req.tool_choice = ToolChoice::Auto;
        req.temperature = Some(0.3);
        req.top_p = Some(0.9);
        req.stop = vec!["END".into()];
        req.response_format = Some(json!({"type": "json_object"}));
        req.thinking = Some("low".into());

        let body = build_generate_content_body(
            None,
            "gemini",
            &session,
            &req,
            Some(2048),
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();

        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Be concise.");
        let params = &body["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());
        assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 2048);
        assert_eq!(body["generationConfig"]["temperature"], 0.3);
        assert_eq!(body["generationConfig"]["topP"], 0.9);
        assert_eq!(body["generationConfig"]["stopSequences"], json!(["END"]));
        assert_eq!(
            body["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            2048
        );
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["functionCall"]["name"], "read_file");
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["response"]["result"],
            "fn main() {}"
        );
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
        let body = build_generate_content_body(
            None,
            "gemini",
            &session,
            &req,
            None,
            None,
            &ProviderCapabilities::default(),
        )
        .unwrap();
        let mode = &body["tools"][0]["functionDeclarations"][0]["parameters"]["properties"]["mode"];
        assert_eq!(mode["type"], "string");
        assert_eq!(mode["enum"], json!(["explore", "review", "verify", "edit"]));
    }
}
