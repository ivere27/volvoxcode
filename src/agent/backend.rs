//! Model transport contract for the agent loop.
use crate::domain::{
    Message, StepTiming, ThoughtBlock, TokenUsage, ToolCall, ToolChoice, ToolDefinition,
};

/// Structured model step input carrying typed messages, JSON Schema tools, and a text fallback.
#[derive(Debug, Clone)]
pub struct AgentStepRequest {
    /// 1-based step index in the current agent run.
    pub step: usize,
    /// Incremental messages for this step (e.g. initial `[System, User]`, or `[Tool, ...]`).
    pub messages: Vec<Message>,
    /// Optional full compacted message history sent after context compaction or in stateless mode.
    pub compacted_messages: Option<Vec<Message>>,
    /// Declared tools in JSON Schema format (non-empty when native tools are active).
    pub tools: Vec<ToolDefinition>,
    /// Explicit tool choice policy (`ToolChoice::None` keeps `tools` declared while forbidding tool calls).
    pub tool_choice: ToolChoice,
    /// True on step 1 of an agent run.
    pub is_first_step: bool,
    /// Rendered plain-text fallback prompt for text-only / Web providers and mock backends.
    pub fallback_prompt: String,
    /// Optional structured initial prompt (present on non-native step 1 when tools are active)
    /// so Web transports can separate bulky context sections into a sidecar attachment without
    /// string-scraping rendered delimiters.
    pub initial_prompt: Option<super::prompts::InitialPrompt>,
    /// Optional per-turn idle timeout hint (`Some(0)` = unlimited, `None` = backend default).
    pub idle_timeout_secs: Option<u64>,
    /// Optional per-turn first-byte timeout hint (`Some(0)` = unlimited, `None` = provider default).
    pub first_byte_timeout_secs: Option<u64>,
}

/// Structured model step output carrying prose text, native tool calls, thoughts, timing, and token usage.
#[derive(Debug, Clone, Default)]
pub struct AgentStepResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub thoughts: Vec<ThoughtBlock>,
    pub timing: StepTiming,
    pub usage: Option<TokenUsage>,
    pub finish_reason: Option<String>,
}

pub trait AgentBackend: Send {
    fn set_events(&mut self, _events: super::EventSink) {}
    fn set_cancel(&mut self, _cancel: super::CancelToken) {}
    fn retry_safe(&self) -> bool {
        false
    }
    /// Whether this backend supports native JSON Schema `tools[]` and `Role::Tool` roundtrips.
    fn supports_native_tools(&mut self) -> bool {
        false
    }
    /// Optional context window size (in tokens) reported by the underlying provider.
    fn context_window(&mut self) -> Option<u32> {
        None
    }
    fn add_artifacts(&mut self, artifacts: &[String]) -> Result<(), String> {
        if artifacts.is_empty() {
            Ok(())
        } else {
            Err("backend does not support attachments".into())
        }
    }
    /// Replace ephemeral tool images for the next model call, without retaining user files.
    fn set_step_artifacts(&mut self, artifacts: &[String]) -> Result<(), String> {
        if artifacts.is_empty() {
            Ok(())
        } else {
            Err("backend does not support tool images".into())
        }
    }
    fn reset_session(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn ask_step(
        &mut self,
        prompt: &str,
        is_first_step: bool,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<String, String>;

    /// Execute one structured agent step. Defaults to delegating to `ask_step` with `fallback_prompt`.
    fn ask_structured(
        &mut self,
        req: &AgentStepRequest,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<AgentStepResponse, String> {
        let text = self.ask_step(&req.fallback_prompt, req.is_first_step, on_chunk)?;
        Ok(AgentStepResponse {
            text,
            ..Default::default()
        })
    }
}
