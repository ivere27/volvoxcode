//! Pure SSE state machine for Anthropic `/v1/messages` streams.

use crate::{
    domain::{
        ErrorCode, Result, ServiceError, StepTiming, ThoughtBlock, TokenUsage, ToolCall, ToolKind,
    },
    provider::api::StreamTimingTracker,
    service::Emit,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const PING_EMIT_MIN_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct PartialToolUse {
    id: String,
    name: String,
    input_json: String,
    direct_input: Option<Value>,
}

#[derive(Debug)]
enum PartialThought {
    Plain { text: String, signature: String },
    Redacted { data: String },
}

#[derive(Debug, Default)]
pub struct CompletedAnthropicSse {
    pub text: String,
    pub thoughts: Vec<ThoughtBlock>,
    pub timing: StepTiming,
    pub tool_calls: Vec<ToolCall>,
    pub model: Option<String>,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(Default)]
pub struct AnthropicSseAccumulator {
    text: String,
    thought_blocks: BTreeMap<usize, PartialThought>,
    timing: StreamTimingTracker,
    tool_blocks: BTreeMap<usize, PartialToolUse>,
    model: Option<String>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
    last_ping_emit: Option<Instant>,
    done: bool,
}

impl AnthropicSseAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn feed_data(&mut self, data: &str, emit: Emit<'_>) -> Result<()> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(trimmed).map_err(|e| {
            ServiceError::new(
                ErrorCode::TransportDisconnected,
                "sse",
                format!("invalid Anthropic SSE JSON chunk: {e}"),
            )
        })?;
        let kind = chunk.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message_start" => {
                if let Some(msg) = chunk.get("message") {
                    if let Some(model) = msg.get("model").and_then(Value::as_str) {
                        if !model.trim().is_empty() {
                            self.model = Some(model.to_owned());
                        }
                    }
                    if let Some(usage) = msg.get("usage").filter(|u| u.is_object()) {
                        self.merge_usage(usage);
                    }
                }
            }
            "content_block_start" => {
                let index = chunk.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = chunk.get("content_block") {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let direct_input = block
                                .get("input")
                                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                                .cloned();
                            self.tool_blocks.insert(
                                index,
                                PartialToolUse {
                                    id,
                                    name,
                                    input_json: String::new(),
                                    direct_input,
                                },
                            );
                        }
                        "text" => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    self.timing.on_text();
                                    self.text.push_str(text);
                                    emit("text_delta", json!({"text": text}))?;
                                }
                            }
                        }
                        "thinking" => {
                            let initial_text = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let initial_sig = block
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            self.thought_blocks.insert(
                                index,
                                PartialThought::Plain {
                                    text: initial_text.to_owned(),
                                    signature: initial_sig.to_owned(),
                                },
                            );
                            if !initial_text.is_empty() {
                                self.timing.on_thought();
                                emit(
                                    "thought_delta",
                                    json!({"index": index, "text": initial_text}),
                                )?;
                            }
                        }
                        "redacted_thinking" => {
                            let data = block
                                .get("data")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !data.is_empty() {
                                self.timing.on_thought();
                                self.thought_blocks.insert(
                                    index,
                                    PartialThought::Redacted {
                                        data: data.to_owned(),
                                    },
                                );
                                emit(
                                    "thought_redacted",
                                    json!({"index": index, "bytes": data.len()}),
                                )?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = chunk.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = chunk.get("delta") {
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    self.timing.on_text();
                                    self.text.push_str(text);
                                    emit("text_delta", json!({"text": text}))?;
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(thinking) = delta.get("thinking").and_then(Value::as_str) {
                                if !thinking.is_empty() {
                                    self.timing.on_thought();
                                    let entry =
                                        self.thought_blocks.entry(index).or_insert_with(|| {
                                            PartialThought::Plain {
                                                text: String::new(),
                                                signature: String::new(),
                                            }
                                        });
                                    if let PartialThought::Plain { text, .. } = entry {
                                        text.push_str(thinking);
                                    }
                                    emit(
                                        "thought_delta",
                                        json!({"index": index, "text": thinking}),
                                    )?;
                                }
                            }
                        }
                        "signature_delta" => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                if !sig.is_empty() {
                                    let entry =
                                        self.thought_blocks.entry(index).or_insert_with(|| {
                                            PartialThought::Plain {
                                                text: String::new(),
                                                signature: String::new(),
                                            }
                                        });
                                    if let PartialThought::Plain { signature, .. } = entry {
                                        signature.push_str(sig);
                                    }
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            {
                                let entry = self.tool_blocks.entry(index).or_default();
                                entry.input_json.push_str(partial);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = chunk.get("delta") {
                    if let Some(reason) = delta.get("stop_reason").and_then(Value::as_str) {
                        if !reason.is_empty() {
                            self.finish_reason = Some(map_stop_reason(reason));
                        }
                    }
                }
                if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
                    self.merge_usage(usage);
                }
            }
            "message_stop" => {
                self.done = true;
            }
            "message" => {
                if let Some(model) = chunk.get("model").and_then(Value::as_str) {
                    if !model.trim().is_empty() {
                        self.model = Some(model.to_owned());
                    }
                }
                if let Some(reason) = chunk.get("stop_reason").and_then(Value::as_str) {
                    if !reason.is_empty() {
                        self.finish_reason = Some(map_stop_reason(reason));
                    }
                }
                if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
                    self.merge_usage(usage);
                }
                if let Some(content) = chunk.get("content").and_then(Value::as_array) {
                    for (idx, block) in content.iter().enumerate() {
                        match block.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text" => {
                                if let Some(text) = block.get("text").and_then(Value::as_str) {
                                    if !text.is_empty() {
                                        self.timing.on_text();
                                        self.text.push_str(text);
                                        emit("text_delta", json!({"text": text}))?;
                                    }
                                }
                            }
                            "thinking" => {
                                let thinking = block
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let sig = block
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if !thinking.is_empty() || !sig.is_empty() {
                                    self.timing.on_thought();
                                    self.thought_blocks.insert(
                                        idx,
                                        PartialThought::Plain {
                                            text: thinking.to_owned(),
                                            signature: sig.to_owned(),
                                        },
                                    );
                                    if !thinking.is_empty() {
                                        emit(
                                            "thought_delta",
                                            json!({"index": idx, "text": thinking}),
                                        )?;
                                    }
                                }
                            }
                            "redacted_thinking" => {
                                if let Some(data) = block.get("data").and_then(Value::as_str) {
                                    if !data.is_empty() {
                                        self.timing.on_thought();
                                        self.thought_blocks.insert(
                                            idx,
                                            PartialThought::Redacted {
                                                data: data.to_owned(),
                                            },
                                        );
                                        emit(
                                            "thought_redacted",
                                            json!({"index": idx, "bytes": data.len()}),
                                        )?;
                                    }
                                }
                            }
                            "tool_use" => {
                                let id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let name = block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let direct_input = block.get("input").cloned();
                                self.tool_blocks.insert(
                                    idx,
                                    PartialToolUse {
                                        id,
                                        name,
                                        input_json: String::new(),
                                        direct_input,
                                    },
                                );
                            }
                            _ => {}
                        }
                    }
                }
                self.done = true;
            }
            "error" => {
                let err_obj = chunk.get("error").unwrap_or(&chunk);
                let err_type = err_obj.get("type").and_then(Value::as_str).unwrap_or("");
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");
                let code = match err_type {
                    "authentication_error" | "permission_error" => ErrorCode::AuthRequired,
                    "rate_limit_error" | "overloaded_error" => ErrorCode::RateLimited,
                    "invalid_request_error" | "not_found_error" => ErrorCode::InvalidRequest,
                    _ => ErrorCode::TransportDisconnected,
                };
                return Err(ServiceError::new(code, "sse", msg.to_owned()));
            }
            "ping" => {
                if self
                    .last_ping_emit
                    .is_none_or(|t| t.elapsed() >= PING_EMIT_MIN_INTERVAL)
                {
                    self.last_ping_emit = Some(Instant::now());
                    emit("stream_alive", json!({}))?;
                }
            }
            "content_block_stop" => {}
            _ => {}
        }
        Ok(())
    }

    fn merge_usage(&mut self, val: &Value) {
        let cur = self.usage.get_or_insert(TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: None,
            reasoning_tokens: None,
        });
        if let Some(input) = val.get("input_tokens").and_then(Value::as_u64) {
            let cache_read = val
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_create = val
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            cur.input_tokens = input
                .saturating_add(cache_read)
                .saturating_add(cache_create);
            if cache_read > 0 {
                cur.cached_tokens = Some(cache_read);
            }
        } else if let Some(cache_read) = val.get("cache_read_input_tokens").and_then(Value::as_u64)
        {
            if cache_read > 0 {
                cur.cached_tokens = Some(cache_read);
            }
        }
        if let Some(output) = val.get("output_tokens").and_then(Value::as_u64) {
            cur.output_tokens = output;
        }
    }

    pub fn finish(self) -> Result<CompletedAnthropicSse> {
        let mut tool_calls = Vec::with_capacity(self.tool_blocks.len());
        for (i, (_, tc)) in self.tool_blocks.into_iter().enumerate() {
            if tc.name.is_empty() && tc.id.is_empty() {
                continue;
            }
            let arguments = if !tc.input_json.trim().is_empty() {
                serde_json::from_str::<Value>(tc.input_json.trim()).map_err(|e| {
                    ServiceError::new(
                        ErrorCode::TransportDisconnected,
                        "sse",
                        format!(
                            "invalid Anthropic tool_use input JSON for '{}': {e}",
                            tc.name
                        ),
                    )
                })?
            } else if let Some(direct) = tc.direct_input {
                direct
            } else {
                json!({})
            };
            tool_calls.push(ToolCall {
                kind: ToolKind::Function,
                id: if tc.id.is_empty() {
                    format!("toolu_{i}")
                } else {
                    tc.id
                },
                name: tc.name,
                arguments,
            });
        }
        let thoughts = self
            .thought_blocks
            .into_values()
            .filter_map(|tb| match tb {
                PartialThought::Plain { text, signature } => {
                    if text.is_empty() && signature.is_empty() {
                        None
                    } else {
                        Some(ThoughtBlock::Plain {
                            text,
                            signature: (!signature.is_empty()).then_some(signature),
                        })
                    }
                }
                PartialThought::Redacted { data } => {
                    (!data.is_empty()).then_some(ThoughtBlock::Redacted { data })
                }
            })
            .collect();
        Ok(CompletedAnthropicSse {
            text: self.text,
            thoughts,
            timing: self.timing.finish(),
            tool_calls,
            model: self.model,
            finish_reason: self.finish_reason,
            usage: self.usage,
        })
    }
}

fn map_stop_reason(raw: &str) -> String {
    match raw {
        "end_turn" | "stop_sequence" => "stop".into(),
        "tool_use" => "tool_calls".into(),
        "max_tokens" => "length".into(),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_thinking_text_tool_use_and_usage() {
        let mut events = Vec::new();
        let mut acc = AnthropicSseAccumulator::new();
        let mut emit = |kind: &str, data: Value| {
            events.push((kind.to_owned(), data));
            Ok(())
        };

        acc.feed_data(
            &json!({
                "type": "message_start",
                "message": {
                    "model": "claude-sonnet-4-5",
                    "usage": {"input_tokens": 100, "cache_read_input_tokens": 40, "output_tokens": 1}
                }
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "plan "}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {"type": "text", "text": ""}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "text_delta", "text": "hi"}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {"type": "tool_use", "id": "toolu_9", "name": "read_file", "input": {}}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "\"a.rs\"}"}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 27}
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(&json!({"type": "message_stop"}).to_string(), &mut emit)
            .unwrap();

        assert!(acc.is_done());
        let out = acc.finish().unwrap();
        assert_eq!(out.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(out.thoughts, vec![ThoughtBlock::plain("plan ")]);
        assert_eq!(out.text, "hi");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].id, "toolu_9");
        assert_eq!(out.tool_calls[0].name, "read_file");
        assert_eq!(out.tool_calls[0].arguments, json!({"path": "a.rs"}));
        assert_eq!(
            out.usage,
            Some(TokenUsage {
                input_tokens: 140,
                output_tokens: 27,
                cached_tokens: Some(40),
                reasoning_tokens: None,
            })
        );
        assert_eq!(events[0].0, "thought_delta");
        assert_eq!(events[1].0, "text_delta");
    }

    #[test]
    fn preserves_interleaved_plain_signature_and_redacted_thinking_blocks() {
        let mut events = Vec::new();
        let mut acc = AnthropicSseAccumulator::new();
        let mut emit = |kind: &str, data: Value| {
            events.push((kind.to_owned(), data));
            Ok(())
        };

        acc.feed_data(
            &json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}).to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "step A"}}).to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig_123"}}).to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            &json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "ENCRYPTED_BLOB"}}).to_string(),
            &mut emit,
        )
        .unwrap();
        acc.feed_data(&json!({"type": "message_stop"}).to_string(), &mut emit)
            .unwrap();

        let out = acc.finish().unwrap();
        assert_eq!(
            out.thoughts,
            vec![
                ThoughtBlock::Plain {
                    text: "step A".into(),
                    signature: Some("sig_123".into()),
                },
                ThoughtBlock::Redacted {
                    data: "ENCRYPTED_BLOB".into(),
                },
            ]
        );
        assert_eq!(events[0].0, "thought_delta");
        assert_eq!(events[1].0, "thought_redacted");
        assert_eq!(events[1].1["bytes"], 14);
    }

    #[test]
    fn ping_event_emits_throttled_stream_alive() {
        let mut events = Vec::new();
        let mut acc = AnthropicSseAccumulator::new();
        let mut emit = |kind: &str, data: Value| {
            events.push((kind.to_owned(), data));
            Ok(())
        };

        acc.feed_data(&json!({"type": "ping"}).to_string(), &mut emit)
            .unwrap();
        // Immediate second ping within the 5s throttle window must not spam run_events.
        acc.feed_data(&json!({"type": "ping"}).to_string(), &mut emit)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "stream_alive");
    }
}
