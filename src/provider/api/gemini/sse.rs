//! Pure SSE state machine for Gemini REST `:streamGenerateContent?alt=sse` streams.

use crate::{
    domain::{
        ErrorCode, Result, ServiceError, StepTiming, ThoughtBlock, TokenUsage, ToolCall, ToolKind,
    },
    provider::api::StreamTimingTracker,
    service::Emit,
};
use serde_json::{json, Value};

#[derive(Debug, Default)]
pub struct CompletedGeminiSse {
    pub text: String,
    pub thoughts: Vec<ThoughtBlock>,
    pub timing: StepTiming,
    pub tool_calls: Vec<ToolCall>,
    pub model: Option<String>,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(Default)]
pub struct GeminiSseAccumulator {
    text: String,
    thought_text: String,
    thought_signature: Option<String>,
    timing: StreamTimingTracker,
    tool_calls: Vec<ToolCall>,
    model: Option<String>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
}

impl GeminiSseAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn feed_data(&mut self, data: &str, emit: Emit<'_>) -> Result<()> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }
        let parsed: Value = serde_json::from_str(trimmed).map_err(|e| {
            ServiceError::new(
                ErrorCode::TransportDisconnected,
                "sse",
                format!("invalid Gemini SSE JSON chunk: {e}"),
            )
        })?;
        if let Some(arr) = parsed.as_array() {
            for item in arr {
                self.feed_chunk(item, emit)?;
            }
            return Ok(());
        }
        self.feed_chunk(&parsed, emit)
    }

    fn feed_chunk(&mut self, chunk: &Value, emit: Emit<'_>) -> Result<()> {
        if let Some(err) = chunk.get("error") {
            let status = err.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini stream error");
            return Err(super::super::map_http_status_error(status, msg));
        }
        if let Some(model) = chunk.get("modelVersion").and_then(Value::as_str) {
            if !model.trim().is_empty() {
                self.model = Some(model.to_owned());
            }
        }
        if let Some(usage_val) = chunk.get("usageMetadata").filter(|u| u.is_object()) {
            self.usage = Some(parse_usage(usage_val));
        }
        if self.finish_reason.is_none() {
            if let Some(block_reason) = chunk
                .get("promptFeedback")
                .and_then(|pf| pf.get("blockReason"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.finish_reason = Some(map_finish_reason(block_reason));
            }
        }
        if let Some(candidate) = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                if !reason.is_empty() {
                    self.finish_reason = Some(map_finish_reason(reason));
                }
            }
            if let Some(parts) = candidate
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    let is_thought = part
                        .get("thought")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some(sig) = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.thought_signature = Some(sig.to_owned());
                    }
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            if is_thought {
                                self.timing.on_thought();
                                self.thought_text.push_str(text);
                                emit("thought_delta", json!({"index": 0, "text": text}))?;
                            } else {
                                self.timing.on_text();
                                self.text.push_str(text);
                                emit("text_delta", json!({"text": text}))?;
                            }
                        }
                    }
                    if let Some(fc) = part.get("functionCall").filter(|v| v.is_object()) {
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if !name.is_empty() {
                            let id = fc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    format!("gemini_call_{}", self.tool_calls.len())
                                });
                            let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            self.tool_calls.push(ToolCall {
                                kind: ToolKind::Function,
                                id,
                                name,
                                arguments,
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<CompletedGeminiSse> {
        let finish_reason = if !self.tool_calls.is_empty()
            && matches!(self.finish_reason.as_deref(), None | Some("stop"))
        {
            Some("tool_calls".into())
        } else {
            self.finish_reason
        };
        let thoughts = if self.thought_text.is_empty() && self.thought_signature.is_none() {
            Vec::new()
        } else {
            vec![ThoughtBlock::Plain {
                text: self.thought_text,
                signature: self.thought_signature,
            }]
        };
        Ok(CompletedGeminiSse {
            text: self.text,
            thoughts,
            timing: self.timing.finish(),
            tool_calls: self.tool_calls,
            model: self.model,
            finish_reason,
            usage: self.usage,
        })
    }
}

fn parse_usage(val: &Value) -> TokenUsage {
    let input_tokens = val
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let candidates_tokens = val
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = val.get("thoughtsTokenCount").and_then(Value::as_u64);
    let output_tokens = candidates_tokens.saturating_add(reasoning_tokens.unwrap_or(0));
    let cached_tokens = val
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    TokenUsage {
        input_tokens,
        output_tokens,
        cached_tokens,
        reasoning_tokens,
    }
}

fn map_finish_reason(raw: &str) -> String {
    match raw {
        "STOP" => "stop".into(),
        "MAX_TOKENS" => "length".into(),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            "content_filter".into()
        }
        other => other.to_ascii_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_thoughts_text_function_calls_and_usage() {
        let mut events = Vec::new();
        let mut acc = GeminiSseAccumulator::new();
        let mut emit = |kind: &str, data: Value| {
            events.push((kind.to_owned(), data));
            Ok(())
        };

        acc.feed_data(
            &json!({
                "modelVersion": "gemini-2.5-pro",
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"thought": true, "text": "thinking..."},
                            {"text": "hello "}
                        ]
                    }
                }]
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();

        acc.feed_data(
            &json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"functionCall": {"name": "read_file", "args": {"path": "a.rs"}}}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 120,
                    "candidatesTokenCount": 18,
                    "thoughtsTokenCount": 30,
                    "cachedContentTokenCount": 50
                }
            })
            .to_string(),
            &mut emit,
        )
        .unwrap();

        let out = acc.finish().unwrap();
        assert_eq!(out.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(out.thoughts, vec![ThoughtBlock::plain("thinking...")]);
        assert_eq!(out.text, "hello ");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].id, "gemini_call_0");
        assert_eq!(out.tool_calls[0].name, "read_file");
        assert_eq!(out.tool_calls[0].arguments, json!({"path": "a.rs"}));
        assert_eq!(
            out.usage,
            Some(TokenUsage {
                input_tokens: 120,
                output_tokens: 48,
                cached_tokens: Some(50),
                reasoning_tokens: Some(30),
            })
        );
        assert_eq!(events[0].0, "thought_delta");
        assert_eq!(events[1].0, "text_delta");
    }

    #[test]
    fn maps_prompt_feedback_block_reason_to_content_filter() {
        let mut acc = GeminiSseAccumulator::new();
        let mut emit = |_kind: &str, _data: Value| Ok(());
        acc.feed_data(
            &json!({"promptFeedback": {"blockReason": "SAFETY"}}).to_string(),
            &mut emit,
        )
        .unwrap();
        assert_eq!(acc.finish_reason(), Some("content_filter"));
        let out = acc.finish().unwrap();
        assert_eq!(out.finish_reason.as_deref(), Some("content_filter"));
    }
}
