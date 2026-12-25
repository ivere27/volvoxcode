//! Pure SSE state machine for OpenAI-compatible `/chat/completions` streams.

use crate::{
    domain::{
        ErrorCode, Result, ServiceError, StepTiming, ThoughtBlock, TokenUsage, ToolCall, ToolKind,
    },
    provider::api::StreamTimingTracker,
    service::Emit,
};
use serde_json::{json, Value};

#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct CompletedSse {
    pub text: String,
    pub thoughts: Vec<ThoughtBlock>,
    pub timing: StepTiming,
    pub tool_calls: Vec<ToolCall>,
    pub model: Option<String>,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
    pub done: bool,
}

pub struct SseAccumulator {
    reasoning_fields: Vec<String>,
    text: String,
    thought_text: String,
    timing: StreamTimingTracker,
    tool_calls: Vec<PartialToolCall>,
    model: Option<String>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
    done: bool,
}

impl SseAccumulator {
    pub fn new(reasoning_fields: Vec<String>) -> Self {
        Self {
            reasoning_fields,
            text: String::new(),
            thought_text: String::new(),
            timing: StreamTimingTracker::default(),
            tool_calls: Vec::new(),
            model: None,
            finish_reason: None,
            usage: None,
            done: false,
        }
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
        if trimmed == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(trimmed).map_err(|e| {
            ServiceError::new(
                ErrorCode::TransportDisconnected,
                "sse",
                format!("invalid SSE JSON chunk: {e}"),
            )
        })?;
        if let Some(err) = chunk.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error");
            return Err(ServiceError::new(
                ErrorCode::TransportDisconnected,
                "sse",
                msg.to_owned(),
            ));
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str) {
            if !model.trim().is_empty() {
                self.model = Some(model.to_owned());
            }
        }
        if let Some(usage_val) = chunk.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(parse_usage(usage_val));
        }
        if let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                if !reason.is_empty() {
                    self.finish_reason = Some(reason.to_owned());
                }
            }
            if let Some(usage_val) = choice.get("usage").filter(|u| u.is_object()) {
                self.usage = Some(parse_usage(usage_val));
            }
            if let Some(delta) = choice
                .get("delta")
                .or_else(|| choice.get("message"))
                .filter(|d| d.is_object())
            {
                for field in &self.reasoning_fields {
                    if let Some(r) = delta.get(field.as_str()).and_then(Value::as_str) {
                        if !r.is_empty() {
                            self.timing.on_thought();
                            self.thought_text.push_str(r);
                            emit("thought_delta", json!({"index": 0, "text": r}))?;
                        }
                        break;
                    }
                }
                if let Some(content) = delta.get("content").and_then(Value::as_str) {
                    if !content.is_empty() {
                        self.timing.on_text();
                        self.text.push_str(content);
                        emit("text_delta", json!({"text": content}))?;
                    }
                }
                if let Some(tc_arr) = delta.get("tool_calls").and_then(Value::as_array) {
                    for item in tc_arr {
                        let id_opt = item
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty());
                        let index = match item.get("index").and_then(Value::as_u64) {
                            Some(idx) => idx as usize,
                            None => {
                                if let Some(id) = id_opt {
                                    self.tool_calls
                                        .iter()
                                        .position(|tc| tc.id == id)
                                        .unwrap_or(self.tool_calls.len())
                                } else {
                                    self.tool_calls.len().saturating_sub(1)
                                }
                            }
                        };
                        while self.tool_calls.len() <= index {
                            self.tool_calls.push(PartialToolCall::default());
                        }
                        let entry = &mut self.tool_calls[index];
                        if let Some(id) = id_opt {
                            entry.id = id.to_owned();
                        }
                        if let Some(func) = item.get("function") {
                            if let Some(name) = func.get("name").and_then(Value::as_str) {
                                entry.name.push_str(name);
                            }
                            if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                entry.arguments.push_str(args);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<CompletedSse> {
        let mut tool_calls = Vec::with_capacity(self.tool_calls.len());
        for (i, tc) in self.tool_calls.into_iter().enumerate() {
            if tc.name.trim().is_empty() && tc.id.trim().is_empty() {
                continue;
            }
            let raw_args = if tc.arguments.trim().is_empty() {
                "{}"
            } else {
                tc.arguments.trim()
            };
            let arguments: Value = serde_json::from_str(raw_args).map_err(|e| {
                let trunc_note = if self.finish_reason.as_deref() == Some("length") {
                    " (truncated: finish_reason=length)"
                } else {
                    ""
                };
                ServiceError::new(
                    ErrorCode::ToolProtocolInvalid,
                    "sse",
                    format!(
                        "invalid tool_call arguments JSON for '{}': {e}{trunc_note}",
                        tc.name
                    ),
                )
            })?;
            tool_calls.push(ToolCall {
                kind: ToolKind::Function,
                id: if tc.id.is_empty() {
                    format!("call_{i}")
                } else {
                    tc.id
                },
                name: tc.name,
                arguments,
            });
        }
        let thoughts = if self.thought_text.is_empty() {
            Vec::new()
        } else {
            vec![ThoughtBlock::plain(self.thought_text)]
        };
        Ok(CompletedSse {
            text: self.text,
            thoughts,
            timing: self.timing.finish(),
            tool_calls,
            model: self.model,
            finish_reason: self.finish_reason,
            usage: self.usage,
            done: self.done,
        })
    }
}

fn parse_usage(val: &Value) -> TokenUsage {
    let input_tokens = val
        .get("prompt_tokens")
        .or_else(|| val.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = val
        .get("completion_tokens")
        .or_else(|| val.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = val
        .get("prompt_cache_hit_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            val.get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
        });
    let reasoning_tokens = val
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    TokenUsage {
        input_tokens,
        output_tokens,
        cached_tokens,
        reasoning_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_assembles_text_reasoning_tool_calls_without_index_and_usage() {
        let mut events = Vec::new();
        let mut acc = SseAccumulator::new(vec!["reasoning_content".into(), "reasoning".into()]);
        let mut emit = |kind: &str, data: Value| {
            events.push((kind.to_owned(), data));
            Ok(())
        };

        acc.feed_data(
            r#"{"model":"deepseek-reasoner","choices":[{"delta":{"reasoning_content":"step 1 "}}]}"#,
            &mut emit,
        )
        .unwrap();
        acc.feed_data(r#"{"choices":[{"delta":{"content":"hello "}}]}"#, &mut emit)
            .unwrap();
        acc.feed_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"c1","type":"function","function":{"name":"ping","arguments":""}}]}}]}"#,
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{\"x\":1}"}}]},"finish_reason":"tool_calls"}]}"#,
            &mut emit,
        )
        .unwrap();
        acc.feed_data(
            r#"{"usage":{"prompt_tokens":100,"completion_tokens":25,"prompt_cache_hit_tokens":40,"completion_tokens_details":{"reasoning_tokens":15}}}"#,
            &mut emit,
        )
        .unwrap();
        acc.feed_data("[DONE]", &mut emit).unwrap();

        let out = acc.finish().unwrap();
        assert_eq!(out.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(out.thoughts, vec![ThoughtBlock::plain("step 1 ")]);
        assert_eq!(out.text, "hello ");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].id, "c1");
        assert_eq!(out.tool_calls[0].name, "ping");
        assert_eq!(out.tool_calls[0].arguments, json!({"x": 1}));
        assert_eq!(
            out.usage,
            Some(TokenUsage {
                input_tokens: 100,
                output_tokens: 25,
                cached_tokens: Some(40),
                reasoning_tokens: Some(15),
            })
        );
        assert_eq!(events[0].0, "thought_delta");
        assert_eq!(events[0].1["text"], "step 1 ");
        assert_eq!(events[1].0, "text_delta");
        assert_eq!(events[1].1["text"], "hello ");
    }

    #[test]
    fn sse_reports_done_false_when_missing_done_marker() {
        let mut acc = SseAccumulator::new(vec![]);
        let mut emit = |_kind: &str, _data: Value| Ok(());
        acc.feed_data(
            r#"{"choices":[{"delta":{"content":"partial"}}]}"#,
            &mut emit,
        )
        .unwrap();
        let out = acc.finish().unwrap();
        assert_eq!(out.text, "partial");
        assert_eq!(out.finish_reason, None);
        assert!(!out.done);
    }

    #[test]
    fn sse_preserves_length_finish_reason() {
        let mut acc = SseAccumulator::new(vec![]);
        let mut emit = |_kind: &str, _data: Value| Ok(());
        acc.feed_data(
            r#"{"choices":[{"delta":{"content":"cut"},"finish_reason":"length"}]}"#,
            &mut emit,
        )
        .unwrap();
        acc.feed_data("[DONE]", &mut emit).unwrap();
        let out = acc.finish().unwrap();
        assert_eq!(out.text, "cut");
        assert_eq!(out.finish_reason.as_deref(), Some("length"));
        assert!(out.done);
    }

    #[test]
    fn sse_annotates_truncated_tool_call_json_when_finish_reason_is_length() {
        let mut acc = SseAccumulator::new(vec![]);
        let mut emit = |_kind: &str, _data: Value| Ok(());
        acc.feed_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"a.rs\""}}]},"finish_reason":"length"}]}"#,
            &mut emit,
        )
        .unwrap();
        acc.feed_data("[DONE]", &mut emit).unwrap();
        let err = acc.finish().unwrap_err();
        assert_eq!(err.code, ErrorCode::ToolProtocolInvalid);
        assert!(
            err.message.contains("finish_reason=length"),
            "expected truncation note, got: {}",
            err.message
        );
    }
}
