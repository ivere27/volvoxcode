use super::pb;
use crate::{
    domain::{self as d, Result, ServiceError},
    provider::{
        AnthropicApiConfig, GeminiApiConfig, OpenAiCompatConfig, OpenAiCompatDialect,
        ProviderCapabilities, ProviderInfo, ProviderManifest,
    },
};
use prost::Message as _;
use serde_json::{json, Value};
use std::path::PathBuf;

fn json_value(raw: &str) -> Result<Value> {
    if raw.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(raw).map_err(|e| ServiceError::invalid(format!("invalid JSON field: {e}")))
}
fn parse_tool_kind(raw: &str) -> Result<d::ToolKind> {
    match raw {
        "function" => Ok(d::ToolKind::Function),
        "custom" => Ok(d::ToolKind::Custom),
        _ => Err(ServiceError::invalid(format!("invalid tool kind: {raw}"))),
    }
}
fn tool_kind_str(kind: d::ToolKind) -> String {
    match kind {
        d::ToolKind::Function => "function",
        d::ToolKind::Custom => "custom",
    }
    .into()
}
fn parse_role(raw: &str) -> Result<d::Role> {
    match raw {
        "system" => Ok(d::Role::System),
        "developer" => Ok(d::Role::Developer),
        "user" => Ok(d::Role::User),
        "assistant" => Ok(d::Role::Assistant),
        "tool" => Ok(d::Role::Tool),
        _ => Err(ServiceError::invalid(format!("invalid role: {raw}"))),
    }
}
fn role_str(role: d::Role) -> String {
    match role {
        d::Role::System => "system",
        d::Role::Developer => "developer",
        d::Role::User => "user",
        d::Role::Assistant => "assistant",
        d::Role::Tool => "tool",
    }
    .into()
}
pub fn provider_transport_to(t: d::ProviderTransport) -> i32 {
    match t {
        d::ProviderTransport::Unspecified => pb::ProviderTransport::Unspecified as i32,
        d::ProviderTransport::Web => pb::ProviderTransport::Web as i32,
        d::ProviderTransport::Api => pb::ProviderTransport::Api as i32,
    }
}
pub fn provider_transport_from(raw: i32) -> d::ProviderTransport {
    match pb::ProviderTransport::try_from(raw) {
        Ok(pb::ProviderTransport::Web) => d::ProviderTransport::Web,
        Ok(pb::ProviderTransport::Api) => d::ProviderTransport::Api,
        _ => d::ProviderTransport::Unspecified,
    }
}
pub fn auth_mode_to(m: d::AuthMode) -> i32 {
    match m {
        d::AuthMode::Unspecified => pb::AuthMode::Unspecified as i32,
        d::AuthMode::Browser => pb::AuthMode::Browser as i32,
        d::AuthMode::ApiKey => pb::AuthMode::ApiKey as i32,
        d::AuthMode::Optional => pb::AuthMode::Optional as i32,
    }
}
pub fn auth_mode_from(raw: i32) -> d::AuthMode {
    match pb::AuthMode::try_from(raw) {
        Ok(pb::AuthMode::Browser) => d::AuthMode::Browser,
        Ok(pb::AuthMode::ApiKey) => d::AuthMode::ApiKey,
        Ok(pb::AuthMode::Optional) => d::AuthMode::Optional,
        _ => d::AuthMode::Unspecified,
    }
}
pub fn session_mode_from(raw: i32) -> Result<d::SessionMode> {
    match pb::ProviderSessionMode::try_from(raw) {
        Ok(pb::ProviderSessionMode::Unspecified | pb::ProviderSessionMode::Chat) => {
            Ok(d::SessionMode::Chat)
        }
        Ok(pb::ProviderSessionMode::Temporary) => Ok(d::SessionMode::Temporary),
        Err(_) => Err(ServiceError::invalid(format!(
            "invalid session mode: {raw}"
        ))),
    }
}
pub fn session_mode_filter(raw: i32) -> Result<Option<d::SessionMode>> {
    match pb::ProviderSessionMode::try_from(raw) {
        Ok(pb::ProviderSessionMode::Unspecified) => Ok(None),
        Ok(pb::ProviderSessionMode::Chat) => Ok(Some(d::SessionMode::Chat)),
        Ok(pb::ProviderSessionMode::Temporary) => Ok(Some(d::SessionMode::Temporary)),
        Err(_) => Err(ServiceError::invalid(format!(
            "invalid session mode: {raw}"
        ))),
    }
}
pub fn session_mode_to(mode: d::SessionMode) -> i32 {
    match mode {
        d::SessionMode::Chat => pb::ProviderSessionMode::Chat as i32,
        d::SessionMode::Temporary => pb::ProviderSessionMode::Temporary as i32,
    }
}
pub fn session_state_from(raw: i32) -> Result<d::SessionState> {
    match pb::ProviderSessionState::try_from(raw) {
        Ok(pb::ProviderSessionState::Ready) => Ok(d::SessionState::Ready),
        Ok(pb::ProviderSessionState::Running) => Ok(d::SessionState::Running),
        Ok(pb::ProviderSessionState::Closed) => Ok(d::SessionState::Closed),
        Ok(pb::ProviderSessionState::Deleted) => Ok(d::SessionState::Deleted),
        Ok(pb::ProviderSessionState::Invalidated) => Ok(d::SessionState::Invalidated),
        Ok(pb::ProviderSessionState::OutcomeUnknown) => Ok(d::SessionState::OutcomeUnknown),
        Ok(pb::ProviderSessionState::AwaitingHuman) => Ok(d::SessionState::AwaitingHuman),
        Ok(pb::ProviderSessionState::CleanupPending) => Ok(d::SessionState::CleanupPending),
        Ok(pb::ProviderSessionState::Unspecified) | Err(_) => Err(ServiceError::invalid(format!(
            "invalid session state: {raw}"
        ))),
    }
}
pub fn session_state_filter(raw: i32) -> Result<Option<d::SessionState>> {
    match pb::ProviderSessionState::try_from(raw) {
        Ok(pb::ProviderSessionState::Unspecified) => Ok(None),
        _ => session_state_from(raw).map(Some),
    }
}
pub fn session_state_to(state: d::SessionState) -> i32 {
    match state {
        d::SessionState::Ready => pb::ProviderSessionState::Ready as i32,
        d::SessionState::Running => pb::ProviderSessionState::Running as i32,
        d::SessionState::Closed => pb::ProviderSessionState::Closed as i32,
        d::SessionState::Deleted => pb::ProviderSessionState::Deleted as i32,
        d::SessionState::Invalidated => pb::ProviderSessionState::Invalidated as i32,
        d::SessionState::OutcomeUnknown => pb::ProviderSessionState::OutcomeUnknown as i32,
        d::SessionState::AwaitingHuman => pb::ProviderSessionState::AwaitingHuman as i32,
        d::SessionState::CleanupPending => pb::ProviderSessionState::CleanupPending as i32,
    }
}
pub fn session_retention_from(raw: i32) -> Result<d::SessionRetention> {
    match pb::ProviderSessionRetention::try_from(raw) {
        Ok(pb::ProviderSessionRetention::Unspecified) => Ok(d::SessionRetention::Unspecified),
        Ok(pb::ProviderSessionRetention::Ephemeral) => Ok(d::SessionRetention::Ephemeral),
        Ok(pb::ProviderSessionRetention::Retain) => Ok(d::SessionRetention::Retain),
        Err(_) => Err(ServiceError::invalid(format!(
            "invalid session retention: {raw}"
        ))),
    }
}
pub fn session_retention_to(retention: d::SessionRetention) -> i32 {
    match retention {
        d::SessionRetention::Unspecified => pb::ProviderSessionRetention::Unspecified as i32,
        d::SessionRetention::Ephemeral => pb::ProviderSessionRetention::Ephemeral as i32,
        d::SessionRetention::Retain => pb::ProviderSessionRetention::Retain as i32,
    }
}
fn call_from(value: pb::ToolCall) -> Result<d::ToolCall> {
    Ok(d::ToolCall {
        kind: parse_tool_kind(&value.kind)?,
        id: value.id,
        name: value.name,
        arguments: json_value(&value.arguments_json)?,
    })
}
fn call_to(value: d::ToolCall) -> pb::ToolCall {
    pb::ToolCall {
        kind: tool_kind_str(value.kind),
        id: value.id,
        name: value.name,
        arguments_json: value.arguments.to_string(),
    }
}
pub fn request_from(value: pb::TurnRequest) -> Result<d::TurnRequest> {
    let messages = value
        .messages
        .into_iter()
        .map(|m| {
            let blocks = m
                .blocks
                .into_iter()
                .map(|b| {
                    Ok(
                        match b
                            .value
                            .ok_or_else(|| ServiceError::invalid("empty content block"))?
                        {
                            pb::content_block::Value::Text(text) => d::Block::Text { text },
                            pb::content_block::Value::ToolCall(call) => d::Block::ToolCall {
                                call: call_from(call)?,
                            },
                            pb::content_block::Value::ToolResult(r) => d::Block::ToolResult {
                                call_id: r.call_id,
                                content: r.content,
                            },
                            pb::content_block::Value::ArtifactId(artifact_id) => {
                                d::Block::Artifact { artifact_id }
                            }
                            pb::content_block::Value::Thought(thought) => d::Block::Thought {
                                thought: thought_block_from(thought)?,
                            },
                        },
                    )
                })
                .collect::<Result<_>>()?;
            Ok(d::Message {
                role: parse_role(&m.role)?,
                blocks,
            })
        })
        .collect::<Result<_>>()?;
    Ok(d::TurnRequest {
        account_id: value.account_id,
        session_id: value.provider_session_id,
        messages,
        tools: value
            .tools
            .into_iter()
            .map(|t| {
                Ok(d::ToolDefinition {
                    kind: parse_tool_kind(&t.kind)?,
                    name: t.name,
                    description: t.description,
                    parameters: json_value(&t.parameters_json)?,
                })
            })
            .collect::<Result<_>>()?,
        tool_choice: d::ToolChoice::from_value(json_value(&value.tool_choice_json)?),
        parallel_tool_calls: value.parallel_tool_calls,
        output_token_hint: value.output_token_hint,
        model: value.model,
        thinking: value.thinking,
        mode: session_mode_from(value.mode)?,
        artifacts: value.artifacts,
        ephemeral_artifacts: value.ephemeral_artifacts,
        temperature: value.temperature,
        top_p: value.top_p,
        stop: value.stop,
        response_format: value
            .response_format_json
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(json_value)
            .transpose()?,
        timeout_secs: value.timeout_secs,
        first_byte_timeout_secs: value.first_byte_timeout_secs,
        idempotency_key: value.idempotency_key,
        generate_image: value.generate_image,
        retention: session_retention_from(value.retention)?,
        reuse_scope: value.reuse_scope,
        omit_tool_contract: false,
    })
}
pub fn request_to(value: d::TurnRequest) -> pb::TurnRequest {
    pb::TurnRequest {
        account_id: value.account_id,
        provider_session_id: value.session_id,
        messages: value
            .messages
            .into_iter()
            .map(|m| pb::Message {
                role: role_str(m.role),
                blocks: m
                    .blocks
                    .into_iter()
                    .map(|b| pb::ContentBlock {
                        value: Some(match b {
                            d::Block::Text { text } => pb::content_block::Value::Text(text),
                            d::Block::ToolCall { call } => {
                                pb::content_block::Value::ToolCall(call_to(call))
                            }
                            d::Block::ToolResult { call_id, content } => {
                                pb::content_block::Value::ToolResult(pb::ToolResult {
                                    call_id,
                                    content,
                                })
                            }
                            d::Block::Artifact { artifact_id } => {
                                pb::content_block::Value::ArtifactId(artifact_id)
                            }
                            d::Block::Thought { thought } => {
                                pb::content_block::Value::Thought(thought_block_to(thought))
                            }
                        }),
                    })
                    .collect(),
            })
            .collect(),
        tools: value
            .tools
            .into_iter()
            .map(|t| pb::ToolDefinition {
                kind: tool_kind_str(t.kind),
                name: t.name,
                description: t.description,
                parameters_json: t.parameters.to_string(),
            })
            .collect(),
        tool_choice_json: value.tool_choice.to_string(),
        parallel_tool_calls: value.parallel_tool_calls,
        output_token_hint: value.output_token_hint,
        model: value.model,
        thinking: value.thinking,
        mode: session_mode_to(value.mode),
        artifacts: value.artifacts,
        ephemeral_artifacts: value.ephemeral_artifacts,
        temperature: value.temperature,
        top_p: value.top_p,
        stop: value.stop,
        response_format_json: value.response_format.map(|v| v.to_string()),
        timeout_secs: value.timeout_secs,
        first_byte_timeout_secs: value.first_byte_timeout_secs,
        idempotency_key: value.idempotency_key,
        generate_image: value.generate_image,
        retention: session_retention_to(value.retention),
        reuse_scope: value.reuse_scope,
    }
}
pub fn token_usage_to(u: d::TokenUsage) -> pb::TokenUsage {
    pb::TokenUsage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cached_tokens: u.cached_tokens,
        reasoning_tokens: u.reasoning_tokens,
    }
}
pub fn token_usage_from(u: pb::TokenUsage) -> d::TokenUsage {
    d::TokenUsage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cached_tokens: u.cached_tokens,
        reasoning_tokens: u.reasoning_tokens,
    }
}
pub fn thought_block_to(b: d::ThoughtBlock) -> pb::ThoughtBlock {
    pb::ThoughtBlock {
        kind: Some(match b {
            d::ThoughtBlock::Plain { text, signature } => {
                pb::thought_block::Kind::Plain(pb::PlainThought { text, signature })
            }
            d::ThoughtBlock::Redacted { data } => {
                pb::thought_block::Kind::Redacted(pb::RedactedThought { data })
            }
        }),
    }
}
pub fn thought_block_from(b: pb::ThoughtBlock) -> Result<d::ThoughtBlock> {
    match b
        .kind
        .ok_or_else(|| ServiceError::invalid("empty thought block"))?
    {
        pb::thought_block::Kind::Plain(p) => Ok(d::ThoughtBlock::Plain {
            text: p.text,
            signature: p.signature,
        }),
        pb::thought_block::Kind::Redacted(r) => Ok(d::ThoughtBlock::Redacted { data: r.data }),
    }
}
pub fn thought_status_to(s: d::ThoughtStatus) -> i32 {
    (match s {
        d::ThoughtStatus::Available => pb::ThoughtStatus::Available,
        d::ThoughtStatus::HiddenByProvider => pb::ThoughtStatus::HiddenByProvider,
        d::ThoughtStatus::Pruned => pb::ThoughtStatus::Pruned,
        d::ThoughtStatus::TempStatsOnly => pb::ThoughtStatus::TempStatsOnly,
    }) as i32
}
pub fn thought_status_from(raw: i32) -> d::ThoughtStatus {
    match pb::ThoughtStatus::try_from(raw) {
        Ok(pb::ThoughtStatus::HiddenByProvider) => d::ThoughtStatus::HiddenByProvider,
        Ok(pb::ThoughtStatus::Pruned) => d::ThoughtStatus::Pruned,
        Ok(pb::ThoughtStatus::TempStatsOnly) => d::ThoughtStatus::TempStatsOnly,
        _ => d::ThoughtStatus::Available,
    }
}
pub fn step_timing_to(t: d::StepTiming) -> pb::StepTiming {
    pb::StepTiming {
        thinking_ms: t.thinking_ms,
        answer_ms: t.answer_ms,
        tools_ms: t.tools_ms,
    }
}
pub fn step_timing_from(t: pb::StepTiming) -> d::StepTiming {
    d::StepTiming {
        thinking_ms: t.thinking_ms,
        answer_ms: t.answer_ms,
        tools_ms: t.tools_ms,
    }
}
pub fn step_thought_to(t: d::StepThought) -> pb::StepThought {
    pb::StepThought {
        status: thought_status_to(t.status),
        blocks: t.blocks.into_iter().map(thought_block_to).collect(),
        plain_chars: t.plain_chars,
        redacted_count: t.redacted_count,
        redacted_bytes: t.redacted_bytes,
        tokens: t.tokens,
    }
}
pub fn step_thought_from(t: pb::StepThought) -> Result<d::StepThought> {
    Ok(d::StepThought {
        status: thought_status_from(t.status),
        blocks: t
            .blocks
            .into_iter()
            .map(thought_block_from)
            .collect::<Result<_>>()?,
        plain_chars: t.plain_chars,
        redacted_count: t.redacted_count,
        redacted_bytes: t.redacted_bytes,
        tokens: t.tokens,
    })
}
pub fn thought_summary_to(s: d::ThoughtSummaryRecord) -> pb::ThoughtSummary {
    pb::ThoughtSummary {
        id: s.id,
        session_id: s.conversation_id,
        run_id: s.agent_id,
        step: s.step,
        workspace_id: s.workspace,
        provider: s.provider,
        account_id: s.account_id,
        model: s.model,
        thinking_level: s.thinking_level,
        chat_only: s.chat_only,
        temp_chat: s.temp_chat,
        status: thought_status_to(s.status),
        task_preview: s.task_preview,
        context_summary: s.context_summary,
        tools_called: s.tools_called,
        had_tool_error: s.had_tool_error,
        had_retry: s.had_retry,
        plain_chars: s.plain_chars,
        redacted_count: s.redacted_count,
        redacted_bytes: s.redacted_bytes,
        reasoning_tokens: s.reasoning_tokens,
        output_tokens: s.output_tokens,
        timing: Some(step_timing_to(s.timing)),
        snippet: s.snippet,
        created_at_ms: s.created_at,
    }
}
pub fn thought_summary_from(s: pb::ThoughtSummary) -> d::ThoughtSummaryRecord {
    d::ThoughtSummaryRecord {
        id: s.id,
        conversation_id: s.session_id,
        agent_id: s.run_id,
        step: s.step,
        workspace: s.workspace_id,
        provider: s.provider,
        account_id: s.account_id,
        model: s.model,
        thinking_level: s.thinking_level,
        chat_only: s.chat_only,
        temp_chat: s.temp_chat,
        status: thought_status_from(s.status),
        task_preview: s.task_preview,
        context_summary: s.context_summary,
        tools_called: s.tools_called,
        had_tool_error: s.had_tool_error,
        had_retry: s.had_retry,
        plain_chars: s.plain_chars,
        redacted_count: s.redacted_count,
        redacted_bytes: s.redacted_bytes,
        reasoning_tokens: s.reasoning_tokens,
        output_tokens: s.output_tokens,
        timing: s.timing.map(step_timing_from).unwrap_or_default(),
        snippet: s.snippet,
        created_at: s.created_at_ms,
    }
}
pub fn thought_detail_to(d_rec: d::ThoughtDetailRecord) -> pb::ThoughtDetail {
    pb::ThoughtDetail {
        summary: Some(thought_summary_to(d_rec.summary)),
        blocks: d_rec.blocks.into_iter().map(thought_block_to).collect(),
    }
}
pub fn thought_detail_from(p: pb::ThoughtDetail) -> Result<d::ThoughtDetailRecord> {
    let summary = p
        .summary
        .map(thought_summary_from)
        .ok_or_else(|| ServiceError::invalid("missing thought summary"))?;
    let blocks = p
        .blocks
        .into_iter()
        .map(thought_block_from)
        .collect::<Result<_>>()?;
    Ok(d::ThoughtDetailRecord { summary, blocks })
}
pub fn thought_stats_to(s: d::ThoughtStatsRecord) -> pb::ThoughtStats {
    pb::ThoughtStats {
        runs: s.turns,
        steps: s.steps,
        temp_runs: s.temp_turns,
        reasoning_tokens: s.reasoning_tokens,
        output_tokens: s.output_tokens,
        thinking_ms: s.thinking_ms,
        answer_ms: s.answer_ms,
        tools_ms: s.tools_ms,
        redacted_steps: s.redacted_steps,
        redacted_blocks: s.redacted_blocks,
        redacted_bytes: s.redacted_bytes,
        friction_steps: s.friction_steps,
        friction_reasoning_tokens: s.friction_reasoning_tokens,
        retention_days: s.retention_days,
        by_model: s
            .by_model
            .into_iter()
            .map(|m| pb::ModelThoughtStats {
                model: m.model,
                thinking_level: m.thinking_level,
                steps: m.steps,
                reasoning_tokens: m.reasoning_tokens,
                output_tokens: m.output_tokens,
                thinking_ms: m.thinking_ms,
                answer_ms: m.answer_ms,
                tools_ms: m.tools_ms,
                redacted_steps: m.redacted_steps,
                friction_steps: m.friction_steps,
            })
            .collect(),
        top_outliers: s.top_outliers.into_iter().map(thought_summary_to).collect(),
    }
}
pub fn thought_stats_from(s: pb::ThoughtStats) -> d::ThoughtStatsRecord {
    d::ThoughtStatsRecord {
        turns: s.runs,
        steps: s.steps,
        temp_turns: s.temp_runs,
        reasoning_tokens: s.reasoning_tokens,
        output_tokens: s.output_tokens,
        thinking_ms: s.thinking_ms,
        answer_ms: s.answer_ms,
        tools_ms: s.tools_ms,
        redacted_steps: s.redacted_steps,
        redacted_blocks: s.redacted_blocks,
        redacted_bytes: s.redacted_bytes,
        friction_steps: s.friction_steps,
        friction_reasoning_tokens: s.friction_reasoning_tokens,
        retention_days: s.retention_days,
        by_model: s
            .by_model
            .into_iter()
            .map(|m| d::ModelThoughtStatsRecord {
                model: m.model,
                thinking_level: m.thinking_level,
                steps: m.steps,
                reasoning_tokens: m.reasoning_tokens,
                output_tokens: m.output_tokens,
                thinking_ms: m.thinking_ms,
                answer_ms: m.answer_ms,
                tools_ms: m.tools_ms,
                redacted_steps: m.redacted_steps,
                friction_steps: m.friction_steps,
            })
            .collect(),
        top_outliers: s
            .top_outliers
            .into_iter()
            .map(thought_summary_from)
            .collect(),
    }
}
pub fn prune_thoughts_result_to(r: d::PruneThoughtsResultRecord) -> pb::PruneThoughtsResult {
    pb::PruneThoughtsResult {
        effective_days: r.effective_days,
        eligible_steps: r.eligible_steps,
        pruned_steps: r.pruned_steps,
        reclaimed_bytes: r.reclaimed_bytes,
        dry_run: r.dry_run,
    }
}
pub fn prune_thoughts_result_from(r: pb::PruneThoughtsResult) -> d::PruneThoughtsResultRecord {
    d::PruneThoughtsResultRecord {
        effective_days: r.effective_days,
        eligible_steps: r.eligible_steps,
        pruned_steps: r.pruned_steps,
        reclaimed_bytes: r.reclaimed_bytes,
        dry_run: r.dry_run,
    }
}
pub fn result_to(r: d::TurnResult) -> pb::TurnResult {
    pb::TurnResult {
        provider_session_id: r.session_id,
        text: r.text,
        tool_calls: r.tool_calls.into_iter().map(call_to).collect(),
        artifacts: r.artifacts,
        model: r.model,
        elapsed_ms: r.elapsed_ms,
        usage: r.usage.map(token_usage_to),
        finish_reason: r.finish_reason,
        thoughts: r.thoughts.into_iter().map(thought_block_to).collect(),
        timing: Some(step_timing_to(r.timing)),
    }
}
pub fn result_from(r: pb::TurnResult) -> Result<d::TurnResult> {
    Ok(d::TurnResult {
        session_id: r.provider_session_id,
        text: r.text,
        tool_calls: r
            .tool_calls
            .into_iter()
            .map(call_from)
            .collect::<Result<_>>()?,
        artifacts: r.artifacts,
        model: r.model,
        elapsed_ms: r.elapsed_ms,
        usage: r.usage.map(token_usage_from),
        finish_reason: r.finish_reason,
        thoughts: r
            .thoughts
            .into_iter()
            .map(thought_block_from)
            .collect::<Result<_>>()?,
        timing: r.timing.map(step_timing_from).unwrap_or_default(),
    })
}
pub fn turn_to(r: d::Run) -> pb::Turn {
    pb::Turn {
        id: r.id,
        state: r.state,
        request: Some(request_to(r.request)),
        result: r.result.map(result_to),
        error: r.error.map(error_to),
        created_at_ms: r.created_at,
        updated_at_ms: r.updated_at,
    }
}
pub fn turn_from(r: pb::Turn) -> Result<d::Run> {
    let request = request_from(
        r.request
            .ok_or_else(|| ServiceError::invalid("missing turn request"))?,
    )?;
    Ok(d::Run {
        id: r.id,
        provider: d::default_provider(),
        state: r.state,
        request,
        result: r.result.map(result_from).transpose()?,
        error: r.error.map(error_from),
        created_at: r.created_at_ms,
        updated_at: r.updated_at_ms,
    })
}
pub fn event_to(e: d::Event) -> pb::TurnEvent {
    pb::TurnEvent {
        sequence: e.sequence,
        turn_id: e.run_id,
        kind: e.kind,
        data_json: e.data.to_string(),
        at_ms: e.at,
    }
}
pub fn event_from(e: pb::TurnEvent) -> Result<d::Event> {
    Ok(d::Event {
        sequence: e.sequence,
        run_id: e.turn_id,
        kind: e.kind,
        data: json_value(&e.data_json)?,
        at: e.at_ms,
    })
}
fn model_option_to(m: d::ModelOption) -> pb::ModelOption {
    pb::ModelOption {
        mode_id: m.mode_id,
        label: m.label,
        sublabel: m.sublabel,
        selected: m.selected,
        locked: m.locked,
        rate_limit_reset: m.rate_limit_reset,
        index: u32::try_from(m.index).unwrap_or(u32::MAX),
    }
}
fn model_option_from(m: pb::ModelOption) -> d::ModelOption {
    d::ModelOption {
        index: m.index as usize,
        mode_id: m.mode_id,
        label: m.label,
        sublabel: m.sublabel,
        selected: m.selected,
        locked: m.locked,
        rate_limit_reset: m.rate_limit_reset,
    }
}
fn thinking_option_to(t: d::ThinkingOption) -> pb::ThinkingOption {
    pb::ThinkingOption {
        level: t.level,
        label: t.label,
        sublabel: t.sublabel,
        selected: t.selected,
        locked: t.locked,
        rate_limit_reset: t.rate_limit_reset,
        index: u32::try_from(t.index).unwrap_or(u32::MAX),
    }
}
fn thinking_option_from(t: pb::ThinkingOption) -> d::ThinkingOption {
    d::ThinkingOption {
        index: t.index as usize,
        level: t.level,
        label: t.label,
        sublabel: t.sublabel,
        selected: t.selected,
        locked: t.locked,
        rate_limit_reset: t.rate_limit_reset,
    }
}
pub fn catalog_to(account: &str, server: &str, record: d::ModelCatalogRecord) -> pb::ModelCatalog {
    pb::ModelCatalog {
        account_id: account.into(),
        server_id: server.into(),
        checked_at: record.checked_at,
        models: record.models.into_iter().map(model_option_to).collect(),
        thinking: record
            .thinking
            .into_iter()
            .map(thinking_option_to)
            .collect(),
        model_thinking: record
            .model_thinking
            .into_iter()
            .map(|(id, options)| {
                (
                    id,
                    pb::ThinkingOptions {
                        options: options.into_iter().map(thinking_option_to).collect(),
                    },
                )
            })
            .collect(),
        provider: record.provider.unwrap_or_default(),
        adapter: record.adapter,
    }
}
pub fn catalog_from(c: pb::ModelCatalog) -> d::ModelCatalogRecord {
    d::ModelCatalogRecord {
        provider: (!c.provider.is_empty()).then_some(c.provider),
        adapter: c.adapter,
        server_id: Some(c.server_id),
        account_id: Some(c.account_id),
        checked_at: c.checked_at,
        models: c.models.into_iter().map(model_option_from).collect(),
        thinking: c.thinking.into_iter().map(thinking_option_from).collect(),
        model_thinking: c
            .model_thinking
            .into_iter()
            .map(|(id, v)| {
                (
                    id,
                    v.options.into_iter().map(thinking_option_from).collect(),
                )
            })
            .collect(),
        ..Default::default()
    }
}
pub fn error_to(e: ServiceError) -> pb::ErrorDetail {
    use d::ErrorCode::*;
    let (code, grpc_code) = match e.code {
        InvalidRequest => (pb::ErrorCode::InvalidRequest, tonic::Code::InvalidArgument),
        Unauthenticated => (pb::ErrorCode::Unauthenticated, tonic::Code::Unauthenticated),
        PermissionDenied => (
            pb::ErrorCode::PermissionDenied,
            tonic::Code::PermissionDenied,
        ),
        Conflict | WorkspaceConflict => (pb::ErrorCode::Conflict, tonic::Code::Aborted),
        UnsupportedCapability => (
            pb::ErrorCode::UnsupportedCapability,
            tonic::Code::Unimplemented,
        ),
        AuthRequired => (pb::ErrorCode::AuthRequired, tonic::Code::FailedPrecondition),
        VerificationRequired => (
            pb::ErrorCode::VerificationRequired,
            tonic::Code::FailedPrecondition,
        ),
        RateLimited => (pb::ErrorCode::RateLimited, tonic::Code::ResourceExhausted),
        UiContractChanged => (
            pb::ErrorCode::UiContractChanged,
            tonic::Code::FailedPrecondition,
        ),
        TransportDisconnected => (
            pb::ErrorCode::TransportDisconnected,
            tonic::Code::Unavailable,
        ),
        SubmissionOutcomeUnknown => (
            pb::ErrorCode::SubmissionOutcomeUnknown,
            tonic::Code::Aborted,
        ),
        UploadFailed => (pb::ErrorCode::UploadFailed, tonic::Code::Internal),
        MediaDownloadFailed => (pb::ErrorCode::MediaDownloadFailed, tonic::Code::Internal),
        ToolProtocolInvalid => (
            pb::ErrorCode::ToolProtocolInvalid,
            tonic::Code::InvalidArgument,
        ),
        Cancelled => (pb::ErrorCode::Cancelled, tonic::Code::Cancelled),
        DeadlineExceeded => (
            pb::ErrorCode::DeadlineExceeded,
            tonic::Code::DeadlineExceeded,
        ),
        QueueFull => (pb::ErrorCode::QueueFull, tonic::Code::ResourceExhausted),
        NotFound => (pb::ErrorCode::NotFound, tonic::Code::NotFound),
        StorageFailure => (pb::ErrorCode::StorageFailure, tonic::Code::Internal),
        Internal => (pb::ErrorCode::Internal, tonic::Code::Internal),
        SessionUnavailable => (
            pb::ErrorCode::ProviderSessionUnavailable,
            tonic::Code::FailedPrecondition,
        ),
    };
    pb::ErrorDetail {
        code: code as i32,
        message: e.message,
        grpc_code: grpc_code as i32,
        stage: e.stage,
        retry_hint: crate::core::model::retry_hint_from_str(&e.retry),
    }
}
pub fn error_from(e: pb::ErrorDetail) -> ServiceError {
    use d::ErrorCode::*;
    let code = match pb::ErrorCode::try_from(e.code) {
        Ok(pb::ErrorCode::InvalidRequest) => InvalidRequest,
        Ok(pb::ErrorCode::Unauthenticated) => Unauthenticated,
        Ok(pb::ErrorCode::PermissionDenied) => PermissionDenied,
        Ok(pb::ErrorCode::Conflict) => Conflict,
        Ok(pb::ErrorCode::UnsupportedCapability) => UnsupportedCapability,
        Ok(pb::ErrorCode::AuthRequired) => AuthRequired,
        Ok(pb::ErrorCode::VerificationRequired) => VerificationRequired,
        Ok(pb::ErrorCode::RateLimited) => RateLimited,
        Ok(pb::ErrorCode::UiContractChanged) => UiContractChanged,
        Ok(pb::ErrorCode::TransportDisconnected) => TransportDisconnected,
        Ok(pb::ErrorCode::SubmissionOutcomeUnknown) => SubmissionOutcomeUnknown,
        Ok(pb::ErrorCode::UploadFailed) => UploadFailed,
        Ok(pb::ErrorCode::MediaDownloadFailed) => MediaDownloadFailed,
        Ok(pb::ErrorCode::ToolProtocolInvalid) => ToolProtocolInvalid,
        Ok(pb::ErrorCode::Cancelled) => Cancelled,
        Ok(pb::ErrorCode::DeadlineExceeded) => DeadlineExceeded,
        Ok(pb::ErrorCode::QueueFull) => QueueFull,
        Ok(pb::ErrorCode::NotFound) => NotFound,
        Ok(pb::ErrorCode::StorageFailure) => StorageFailure,
        Ok(pb::ErrorCode::ProviderSessionUnavailable) => SessionUnavailable,
        Ok(pb::ErrorCode::Internal | pb::ErrorCode::Unspecified) | Err(_) => Internal,
    };
    let retry = match pb::RetryHint::try_from(e.retry_hint) {
        Ok(pb::RetryHint::Never) => "never",
        Ok(pb::RetryHint::AfterHuman) => "after_human",
        Ok(pb::RetryHint::AfterDelay) => "after_delay",
        Ok(pb::RetryHint::AfterAdapterUpdate) => "after_adapter_update",
        Ok(pb::RetryHint::AfterReconcile) => "after_reconcile",
        _ => "never",
    }
    .to_string();
    ServiceError {
        code,
        message: e.message,
        stage: e.stage,
        retry,
    }
}
pub fn status(e: ServiceError) -> tonic::Status {
    let detail = error_to(e);
    tonic::Status::with_details(
        tonic::Code::from_i32(detail.grpc_code),
        detail.message.clone(),
        detail.encode_to_vec().into(),
    )
}
pub fn from_status(e: tonic::Status) -> ServiceError {
    if let Ok(detail) = pb::ErrorDetail::decode(e.details()) {
        if detail.code != 0 {
            return error_from(detail);
        }
    }
    ServiceError::new(
        match e.code() {
            tonic::Code::Cancelled => d::ErrorCode::Cancelled,
            tonic::Code::DeadlineExceeded => d::ErrorCode::DeadlineExceeded,
            tonic::Code::Unauthenticated | tonic::Code::PermissionDenied => {
                d::ErrorCode::AuthRequired
            }
            _ => d::ErrorCode::TransportDisconnected,
        },
        "rpc",
        e.message(),
    )
}
pub fn from_module(e: synurang_host::RpcError) -> ServiceError {
    if let Ok(detail) = pb::ErrorDetail::decode(e.details.as_slice()) {
        if detail.code != 0 {
            return error_from(detail);
        }
    }
    ServiceError::new(d::ErrorCode::TransportDisconnected, "ffi", e.message)
}
pub fn module_error(e: ServiceError) -> synurang_call::RpcError {
    let detail = error_to(e);
    synurang_call::RpcError {
        code: detail.grpc_code,
        message: detail.message.clone(),
        details: detail.encode_to_vec(),
    }
}
pub fn browser_driver_to(mode: d::BrowserDriverMode) -> i32 {
    match mode {
        d::BrowserDriverMode::Cdp => pb::BrowserDriverMode::Cdp as i32,
        d::BrowserDriverMode::Gui => pb::BrowserDriverMode::Gui as i32,
    }
}
pub fn browser_driver_from(raw: i32) -> Result<d::BrowserDriverMode> {
    match pb::BrowserDriverMode::try_from(raw).unwrap_or(pb::BrowserDriverMode::Unspecified) {
        pb::BrowserDriverMode::Unspecified | pb::BrowserDriverMode::Cdp => {
            Ok(d::BrowserDriverMode::Cdp)
        }
        pb::BrowserDriverMode::Gui => Ok(d::BrowserDriverMode::Gui),
    }
}
pub fn account_browser_to(b: d::AccountBrowser) -> pb::AccountBrowser {
    pb::AccountBrowser {
        port: u32::from(b.port),
        user_data_dir: b.user_data_dir.to_string_lossy().into_owned(),
        profile_directory: b.profile_directory,
        managed: b.managed,
        driver: browser_driver_to(b.driver),
    }
}
pub fn account_browser_from(b: pb::AccountBrowser) -> Result<d::AccountBrowser> {
    let port = u16::try_from(b.port).map_err(|_| ServiceError::invalid("invalid browser port"))?;
    Ok(d::AccountBrowser {
        port,
        user_data_dir: PathBuf::from(b.user_data_dir),
        profile_directory: b.profile_directory.filter(|s| !s.trim().is_empty()),
        managed: b.managed,
        driver: browser_driver_from(b.driver)?,
    })
}
pub fn account_to(a: d::Account) -> pb::Account {
    pb::Account {
        id: a.id,
        provider: a.provider,
        state: a.state,
        identity: a.identity,
        label: a.label,
        browser: a.browser.map(account_browser_to),
        api_key_env: a.api_key_env,
        user_field: a.user_field,
        header_names: a.header_names,
        credentials_configured: a.credentials_configured,
    }
}
pub fn account_from(a: pb::Account) -> Result<d::Account> {
    Ok(d::Account {
        id: a.id,
        provider: if a.provider.is_empty() {
            d::default_provider()
        } else {
            a.provider
        },
        state: a.state,
        identity: a.identity.filter(|s| !s.trim().is_empty()),
        label: a.label.filter(|s| !s.trim().is_empty()),
        browser: a.browser.map(account_browser_from).transpose()?,
        api_key_env: a.api_key_env.filter(|s| !s.trim().is_empty()),
        user_field: a.user_field.filter(|s| !s.trim().is_empty()),
        header_names: a.header_names,
        credentials_configured: a.credentials_configured,
    })
}
pub fn account_credentials_from(c: pb::AccountCredentials) -> d::AccountCredentialsInput {
    d::AccountCredentialsInput {
        api_key: c.api_key,
        api_key_env: c.api_key_env.filter(|s| !s.trim().is_empty()),
        headers: c.headers.into_iter().collect(),
        user_field: c.user_field.filter(|s| !s.trim().is_empty()),
        clear_api_key: c.clear_api_key,
        clear_headers: c.clear_headers,
    }
}
pub fn account_credentials_to(c: d::AccountCredentialsInput) -> pb::AccountCredentials {
    pb::AccountCredentials {
        api_key: c.api_key,
        api_key_env: c.api_key_env,
        headers: c.headers.into_iter().collect(),
        user_field: c.user_field,
        clear_api_key: c.clear_api_key,
        clear_headers: c.clear_headers,
    }
}
pub fn provider_caps_to(c: ProviderCapabilities) -> pb::ProviderCapabilities {
    pb::ProviderCapabilities {
        browser_auth: c.browser_auth,
        temporary_sessions: c.temporary_sessions,
        file_uploads: c.file_uploads,
        image_generation: c.image_generation,
        web_usage: c.web_usage,
        web_history_cleanup: c.web_history_cleanup,
        native_tools: c.native_tools,
        streaming: c.streaming,
        vision: c.vision,
        reasoning: c.reasoning,
        prompt_file_transport: c.prompt_file_transport,
        inline_first_turn_prompt: c.inline_first_turn_prompt,
    }
}
pub fn provider_caps_from(c: pb::ProviderCapabilities) -> ProviderCapabilities {
    ProviderCapabilities {
        browser_auth: c.browser_auth,
        temporary_sessions: c.temporary_sessions,
        file_uploads: c.file_uploads,
        image_generation: c.image_generation,
        web_usage: c.web_usage,
        web_history_cleanup: c.web_history_cleanup,
        native_tools: c.native_tools,
        streaming: c.streaming,
        vision: c.vision,
        reasoning: c.reasoning,
        prompt_file_transport: c.prompt_file_transport,
        inline_first_turn_prompt: c.inline_first_turn_prompt,
    }
}
pub fn provider_info_to(info: ProviderInfo) -> pb::ProviderInfo {
    pb::ProviderInfo {
        id: info.id,
        name: info.name,
        version: info.version,
        transport: provider_transport_to(info.transport),
        kind: info.kind,
        endpoint: info.endpoint,
        default_model: info.default_model,
        source: info.source,
        capabilities: Some(provider_caps_to(info.capabilities)),
        auth_mode: auth_mode_to(info.auth_mode),
        preset: info.preset,
        context_window: info.context_window,
        warnings: info.warnings,
        inline_prompt_chars: Some(info.inline_prompt_chars),
        allow_anonymous: info.allow_anonymous,
        first_byte_timeout_secs: info.first_byte_timeout_secs,
    }
}
pub fn provider_info_from(info: pb::ProviderInfo) -> ProviderInfo {
    ProviderInfo {
        id: info.id,
        name: info.name,
        version: info.version,
        transport: provider_transport_from(info.transport),
        kind: info.kind,
        endpoint: info.endpoint,
        default_model: info.default_model,
        source: info.source,
        capabilities: info
            .capabilities
            .map(provider_caps_from)
            .unwrap_or_default(),
        auth_mode: auth_mode_from(info.auth_mode),
        preset: info.preset,
        context_window: info.context_window,
        warnings: info.warnings,
        inline_prompt_chars: info
            .inline_prompt_chars
            .unwrap_or(crate::provider::DEFAULT_INLINE_PROMPT_CHARS),
        allow_anonymous: info.allow_anonymous,
        first_byte_timeout_secs: info.first_byte_timeout_secs,
    }
}
pub fn provider_spec_to(m: ProviderManifest) -> pb::ProviderSpec {
    let config = if let Some(api) = m.openai_compat {
        Some(pb::provider_spec::Config::OpenaiCompat(
            pb::OpenAiCompatConfig {
                base_url: api.base_url,
                preset: api.preset,
                auth_mode: auth_mode_to(api.auth_mode),
                default_api_key_env: api.default_api_key_env,
                api_key_header: api.api_key_header,
                headers: api.headers.into_iter().collect(),
                static_models: api.static_models,
                wire_api: api.wire_api,
                max_tokens: api.max_tokens,
                context_window: api.context_window,
                connect_timeout_secs: api.connect_timeout_secs,
                first_byte_timeout_secs: api.first_byte_timeout_secs,
                dialect: api.dialect.map(|d| pb::OpenAiCompatDialect {
                    system_role: d.system_role,
                    max_tokens_field: d.max_tokens_field,
                    send_stream_options: d.send_stream_options,
                    reasoning_fields: d.reasoning_fields,
                    reasoning_history_mode: d.reasoning_history_mode,
                    thinking_param_mode: d.thinking_param_mode,
                    extra_body_json: d.extra_body_json,
                }),
            },
        ))
    } else if let Some(api) = m.anthropic_api {
        Some(pb::provider_spec::Config::AnthropicApi(
            pb::AnthropicApiConfig {
                base_url: api.base_url,
                auth_mode: auth_mode_to(api.auth_mode),
                default_api_key_env: api.default_api_key_env,
                anthropic_version: api.anthropic_version,
                headers: api.headers.into_iter().collect(),
                static_models: api.static_models,
                max_tokens: api.max_tokens,
                context_window: api.context_window,
                connect_timeout_secs: api.connect_timeout_secs,
                first_byte_timeout_secs: api.first_byte_timeout_secs,
                extra_body_json: api.extra_body_json,
            },
        ))
    } else if let Some(api) = m.gemini_api {
        Some(pb::provider_spec::Config::GeminiApi(pb::GeminiApiConfig {
            base_url: api.base_url,
            auth_mode: auth_mode_to(api.auth_mode),
            default_api_key_env: api.default_api_key_env,
            api_key_header: api.api_key_header,
            headers: api.headers.into_iter().collect(),
            static_models: api.static_models,
            max_tokens: api.max_tokens,
            context_window: api.context_window,
            connect_timeout_secs: api.connect_timeout_secs,
            first_byte_timeout_secs: api.first_byte_timeout_secs,
            extra_body_json: api.extra_body_json,
        }))
    } else {
        Some(pb::provider_spec::Config::Web(pb::WebProviderConfig {
            entry_url: m.entry_url.unwrap_or_default(),
            allowed_origins: m.allowed_origins,
            auth_url_substrings: m.auth_url_substrings,
            chat_url_prefixes: m.chat_url_prefixes,
            reusable_path_prefixes: m.reusable_path_prefixes,
            usage_url: m.usage_url,
            requires_models_control: m.requires_models_control,
            observer_binding: m.observer_binding,
            scripts_dir: m.scripts_dir.map(|p| p.to_string_lossy().into_owned()),
            scripts: m.scripts.into_iter().collect(),
            inline_prompt_chars: m.inline_prompt_chars,
            allow_anonymous: m.allow_anonymous,
        }))
    };
    pb::ProviderSpec {
        id: m.id,
        name: m.name,
        version: m.version,
        default_model: m.default_model,
        capabilities: Some(provider_caps_to(m.capabilities)),
        config,
    }
}
pub fn provider_manifest_from(r: pb::ProviderSpec) -> ProviderManifest {
    let version = if r.version.is_empty() {
        "v1".into()
    } else {
        r.version
    };
    let capabilities = r.capabilities.map(provider_caps_from).unwrap_or_default();
    match r.config {
        Some(pb::provider_spec::Config::OpenaiCompat(api)) => ProviderManifest {
            id: r.id,
            name: r.name,
            version,
            kind: "openai_compat".into(),
            default_model: r.default_model,
            capabilities,
            openai_compat: Some(OpenAiCompatConfig {
                base_url: api.base_url,
                preset: api.preset.filter(|s| !s.trim().is_empty()),
                auth_mode: auth_mode_from(api.auth_mode),
                default_api_key_env: api.default_api_key_env.filter(|s| !s.trim().is_empty()),
                api_key_header: api.api_key_header.filter(|s| !s.trim().is_empty()),
                headers: api.headers.into_iter().collect(),
                static_models: api.static_models,
                wire_api: api.wire_api,
                max_tokens: api.max_tokens,
                context_window: api.context_window,
                connect_timeout_secs: api.connect_timeout_secs,
                first_byte_timeout_secs: api.first_byte_timeout_secs,
                dialect: api.dialect.map(|d| OpenAiCompatDialect {
                    system_role: d.system_role,
                    max_tokens_field: d.max_tokens_field,
                    send_stream_options: d.send_stream_options,
                    reasoning_fields: d.reasoning_fields,
                    reasoning_history_mode: d.reasoning_history_mode,
                    thinking_param_mode: d.thinking_param_mode,
                    extra_body_json: d.extra_body_json.filter(|s| !s.trim().is_empty()),
                }),
            }),
            ..Default::default()
        },
        Some(pb::provider_spec::Config::AnthropicApi(api)) => ProviderManifest {
            id: r.id,
            name: r.name,
            version,
            kind: "anthropic_api".into(),
            default_model: r.default_model,
            capabilities,
            anthropic_api: Some(AnthropicApiConfig {
                base_url: api.base_url,
                auth_mode: auth_mode_from(api.auth_mode),
                default_api_key_env: api.default_api_key_env.filter(|s| !s.trim().is_empty()),
                anthropic_version: api.anthropic_version.filter(|s| !s.trim().is_empty()),
                headers: api.headers.into_iter().collect(),
                static_models: api.static_models,
                max_tokens: api.max_tokens,
                context_window: api.context_window,
                connect_timeout_secs: api.connect_timeout_secs,
                first_byte_timeout_secs: api.first_byte_timeout_secs,
                extra_body_json: api.extra_body_json.filter(|s| !s.trim().is_empty()),
            }),
            ..Default::default()
        },
        Some(pb::provider_spec::Config::GeminiApi(api)) => ProviderManifest {
            id: r.id,
            name: r.name,
            version,
            kind: "gemini_api".into(),
            default_model: r.default_model,
            capabilities,
            gemini_api: Some(GeminiApiConfig {
                base_url: api.base_url,
                auth_mode: auth_mode_from(api.auth_mode),
                default_api_key_env: api.default_api_key_env.filter(|s| !s.trim().is_empty()),
                api_key_header: api.api_key_header.filter(|s| !s.trim().is_empty()),
                headers: api.headers.into_iter().collect(),
                static_models: api.static_models,
                max_tokens: api.max_tokens,
                context_window: api.context_window,
                connect_timeout_secs: api.connect_timeout_secs,
                first_byte_timeout_secs: api.first_byte_timeout_secs,
                extra_body_json: api.extra_body_json.filter(|s| !s.trim().is_empty()),
            }),
            ..Default::default()
        },
        Some(pb::provider_spec::Config::Web(web)) => ProviderManifest {
            id: r.id,
            name: r.name,
            version,
            kind: "web_provider".into(),
            entry_url: (!web.entry_url.is_empty()).then_some(web.entry_url),
            allowed_origins: web.allowed_origins,
            auth_url_substrings: web.auth_url_substrings,
            chat_url_prefixes: web.chat_url_prefixes,
            reusable_path_prefixes: web.reusable_path_prefixes,
            usage_url: web.usage_url,
            observer_binding: web.observer_binding,
            requires_models_control: web.requires_models_control,
            allow_anonymous: web.allow_anonymous,
            default_model: r.default_model,
            scripts_dir: web.scripts_dir.map(PathBuf::from),
            scripts: web.scripts.into_iter().collect(),
            capabilities,
            inline_prompt_chars: web.inline_prompt_chars,
            openai_compat: None,
            anthropic_api: None,
            gemini_api: None,
        },
        None => ProviderManifest {
            id: r.id,
            name: r.name,
            version,
            kind: "web_provider".into(),
            default_model: r.default_model,
            capabilities,
            ..Default::default()
        },
    }
}
pub fn session_to(s: d::Session) -> pb::ProviderSession {
    let continuable = s.is_continuable();
    pb::ProviderSession {
        id: s.id,
        account_id: s.account_id,
        mode: session_mode_to(s.mode),
        state: session_state_to(s.state),
        model: s.model,
        thinking: s.thinking,
        last_used_ms: s.last_used,
        remote_turns: s.remote_turns,
        provider: s.provider,
        reuse_scope: s.reuse_scope,
        continuable,
        transport: provider_transport_to(s.transport),
    }
}
pub fn session_json(s: pb::ProviderSession) -> Value {
    let mode = match pb::ProviderSessionMode::try_from(s.mode) {
        Ok(pb::ProviderSessionMode::Chat) => "chat",
        Ok(pb::ProviderSessionMode::Temporary) => "temporary",
        _ => "unspecified",
    };
    let state = session_state_from(s.state).map_or("unspecified", d::SessionState::as_str);
    let transport = provider_transport_from(s.transport).as_str();
    json!({
        "id": s.id,
        "account_id": s.account_id,
        "provider": s.provider,
        "mode": mode,
        "state": state,
        "model": s.model,
        "thinking": s.thinking,
        "last_used": s.last_used_ms,
        "remote_turns": s.remote_turns,
        "reuse_scope": s.reuse_scope,
        "continuable": s.continuable,
        "transport": transport,
    })
}
pub fn artifact_to(a: d::Artifact) -> pb::ArtifactMeta {
    pb::ArtifactMeta {
        id: a.id,
        scope: a.scope,
        sha256: a.hash,
        mime: a.mime,
        name: a.name,
        size: a.size,
        origin: a.origin,
        created_at_ms: a.created_at,
    }
}
pub fn usage_to(u: d::UsageSummary) -> pb::Usage {
    pb::Usage {
        queued: u.queued,
        running: u.running,
        input_chars: u.input_chars,
        output_chars: u.output_chars,
        completed: u.completed,
        submitted_chars: u.submitted_chars,
        reused_turns: u.reused_turns,
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cached_tokens: u.cached_tokens,
        reasoning_tokens: u.reasoning_tokens,
    }
}
pub fn usage_from(u: pb::Usage) -> d::UsageSummary {
    let tokens = match (u.input_tokens, u.output_tokens) {
        (Some(i), Some(o)) => Some(i.saturating_add(o)),
        _ => None,
    };
    d::UsageSummary {
        queued: u.queued,
        running: u.running,
        input_chars: u.input_chars,
        output_chars: u.output_chars,
        completed: u.completed,
        submitted_chars: u.submitted_chars,
        reused_turns: u.reused_turns,
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cached_tokens: u.cached_tokens,
        reasoning_tokens: u.reasoning_tokens,
        tokens,
    }
}
pub fn chat_cleanup_to(c: d::ChatCleanupSummary) -> pb::ChatCleanupStatus {
    pb::ChatCleanupStatus {
        pending: c.pending,
        running: c.running,
        failed: c.failed,
        completed: c.completed,
        unmapped: c.unmapped,
        last_error: c.last_error,
    }
}
pub fn web_history_to(w: d::WebHistoryCleanupState) -> pb::WebHistoryCleanupStatus {
    pb::WebHistoryCleanupStatus {
        account_id: w.account_id,
        state: w.state,
        deleted: w.deleted,
        error: w.error,
        started_at: w.started_at,
        updated_at: w.updated_at,
    }
}
pub fn web_history_from(w: &pb::WebHistoryCleanupStatus) -> d::WebHistoryCleanupState {
    d::WebHistoryCleanupState {
        account_id: w.account_id.clone(),
        state: w.state.clone(),
        deleted: w.deleted,
        error: w.error.clone(),
        started_at: w.started_at,
        updated_at: w.updated_at,
    }
}
pub fn web_usage_to(w: d::WebUsageReport) -> pb::WebUsage {
    pb::WebUsage {
        account_id: w.account_id,
        server_id: w.server_id,
        checked_at: w.checked_at,
        plan: w.plan,
        limits: w
            .limits
            .into_iter()
            .map(|l| pb::WebUsageLimit {
                label: l.label,
                used: l.used,
                remaining: l.remaining,
                limit: l.limit,
                reset: l.reset,
                status: l.status,
                detail: l.detail,
                used_percent: l.used_percent,
            })
            .collect(),
        notice: w.notice,
        updated_label: w.updated_label,
        timezone: w.timezone,
    }
}
pub fn api_quota_to(q: d::ApiQuotaReport) -> pb::ApiQuota {
    pb::ApiQuota {
        provider_id: q.provider_id,
        account_id: q.account_id,
        server_id: q.server_id,
        lines: q
            .lines
            .into_iter()
            .map(|l| pb::QuotaLine {
                label: l.label,
                value: l.value,
            })
            .collect(),
        note: q.note,
        checked_at: q.checked_at,
    }
}
pub fn scoped_usage_to(s: d::ScopedUsageSummary) -> pb::ScopedUsage {
    pb::ScopedUsage {
        provider: s.provider,
        account_id: s.account_id,
        usage: Some(usage_to(s.usage)),
    }
}
pub fn scoped_usage_from(s: pb::ScopedUsage) -> d::ScopedUsageSummary {
    d::ScopedUsageSummary {
        provider: s.provider,
        account_id: s.account_id,
        usage: s.usage.map(usage_from).unwrap_or_default(),
    }
}
pub fn account_usage_to_json(u: pb::AccountUsage) -> Value {
    let by_provider: Vec<d::ScopedUsageSummary> =
        u.by_provider.into_iter().map(scoped_usage_from).collect();
    let total = u.total.map(usage_from);
    let (kind, web, api) = match u.quota {
        Some(pb::account_usage::Quota::Web(w)) => ("web", Some(json!(w)), None),
        Some(pb::account_usage::Quota::Api(a)) => ("api", None, Some(json!(a))),
        None => ("unknown", None, None),
    };
    json!({
        "account_id": u.account_id,
        "provider_id": u.provider_id,
        "server_id": u.server_id,
        "kind": kind,
        "web": web,
        "api": api,
        "by_provider": by_provider,
        "total": total,
    })
}
pub fn login_status_to(l: d::LoginStatus) -> pb::LoginStatus {
    pb::LoginStatus {
        state: l.state,
        error: l.error,
    }
}
pub fn login_status_from(l: pb::LoginStatus) -> d::LoginStatus {
    d::LoginStatus {
        state: l.state,
        error: l.error,
    }
}
pub fn account_view_mode_from_headless(headless: Option<bool>) -> i32 {
    match headless {
        Some(true) => pb::AccountViewMode::Hidden as i32,
        Some(false) => pb::AccountViewMode::Visible as i32,
        None => pb::AccountViewMode::Unspecified as i32,
    }
}
pub fn account_view_mode_to_headless(mode: i32) -> Result<bool> {
    match pb::AccountViewMode::try_from(mode) {
        Ok(pb::AccountViewMode::Hidden) => Ok(true),
        Ok(pb::AccountViewMode::Visible) => Ok(false),
        _ => Err(ServiceError::invalid(
            "account view mode must be 'hidden' or 'visible'",
        )),
    }
}
pub fn account_view_mode_parse(raw: &str) -> Result<i32> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hidden" | "hide" => Ok(pb::AccountViewMode::Hidden as i32),
        "visible" | "view" => Ok(pb::AccountViewMode::Visible as i32),
        other => Err(ServiceError::invalid(format!(
            "invalid account view mode '{other}': expected 'visible' or 'hidden'"
        ))),
    }
}
pub fn account_session_status_to(b: d::BrowserStatusRecord) -> pb::AccountSessionStatus {
    pb::AccountSessionStatus {
        account_id: b.account_id,
        provider_id: b.provider_id,
        active_in_browser: b.active_in_browser,
        connected: b.connected,
        endpoint: b.endpoint,
        browser: b.browser,
        user_data_dir: b.user_data_dir.to_string_lossy().into_owned(),
        profile_directory: b.profile_directory,
        profile_matches: b.profile_matches,
        view_mode: account_view_mode_from_headless(b.headless),
        owned_sessions: b.owned_sessions,
        last_verified_sign_in: b.last_verified_sign_in,
        checked_at: b.checked_at,
        login: b.login.map(login_status_to),
    }
}
pub fn account_session_status_json(s: pb::AccountSessionStatus) -> Value {
    let view_mode = match pb::AccountViewMode::try_from(s.view_mode) {
        Ok(pb::AccountViewMode::Hidden) => "hidden",
        Ok(pb::AccountViewMode::Visible) => "visible",
        _ => "stopped",
    };
    json!({
        "account_id": s.account_id,
        "provider_id": s.provider_id,
        "active_in_browser": s.active_in_browser,
        "connected": s.connected,
        "endpoint": s.endpoint,
        "browser": s.browser,
        "user_data_dir": s.user_data_dir,
        "profile_directory": s.profile_directory,
        "profile_matches": s.profile_matches,
        "view_mode": view_mode,
        "owned_sessions": s.owned_sessions,
        "last_verified_sign_in": s.last_verified_sign_in,
        "checked_at": s.checked_at,
        "login": s.login,
    })
}
pub fn turn_summary_to(t: d::TurnSummaryRecord) -> pb::TurnSummary {
    pb::TurnSummary {
        id: t.id,
        account_id: t.account_id,
        state: t.state,
        input_chars: t.input_chars,
        output_chars: t.output_chars,
        updated_at_ms: t.updated_at,
    }
}
pub fn knowledge_excerpt_to(e: crate::knowledge::Excerpt) -> pb::KnowledgeExcerpt {
    pb::KnowledgeExcerpt {
        source: e.source,
        path: e.path,
        line: e.line as u64,
        text: e.text,
        hash: e.hash,
        citation: e.citation,
    }
}
pub fn status_from(status: pb::HostStatus) -> Value {
    let accounts: Vec<_> = status
        .accounts
        .into_iter()
        .map(|a| {
            let c = a.catalog.map(catalog_from).unwrap_or_default();
            json!({
                "id": a.id,
                "provider": a.provider,
                "state": a.state,
                "identity": a.identity,
                "label": a.label,
                "active": a.active,
                "selected_model": a.selected_model,
                "browser": a.browser,
                "browser_active": a.browser_active,
                "models": c.models,
                "thinking": c.thinking,
                "model_thinking": c.model_thinking,
                "login": a.login,
                "credentials_configured": a.credentials_configured,
                "api_key_env": a.api_key_env,
                "header_names": a.header_names,
            })
        })
        .collect();
    let providers: Vec<_> = status
        .providers
        .into_iter()
        .map(provider_info_from)
        .collect();
    let usage = status.usage.unwrap_or_default();
    json!({
        "server_id": status.server_id,
        "runtime": status.runtime,
        "active_runs": status.active_runs,
        "pending_interactions": status.pending_interactions,
        "accounts": accounts,
        "active_account_id": status.active_account_id,
        "queued": usage.queued,
        "running": usage.running,
        "usage": usage,
        "providers": providers,
        "provider_connection": status.provider_connection,
        "chat_cleanup": status.chat_cleanup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_prompt_threshold_survives_wire_roundtrips_and_omitted_defaults() {
        for setting in [None, Some(0), Some(1234), Some(4000)] {
            let mut manifest: ProviderManifest = serde_json::from_value(json!({
                "id": "test-web", "name": "Test Web"
            }))
            .unwrap();
            manifest.inline_prompt_chars = setting;
            let roundtrip = provider_manifest_from(provider_spec_to(manifest.clone()));
            assert_eq!(roundtrip, manifest);
            assert_eq!(
                roundtrip.resolved_inline_prompt_chars(),
                setting.unwrap_or(crate::provider::DEFAULT_INLINE_PROMPT_CHARS)
            );
            let wire = pb::ProviderInfo {
                id: "test-web".into(),
                name: "Test Web".into(),
                version: "v1".into(),
                transport: pb::ProviderTransport::Web as i32,
                kind: "web_provider".into(),
                source: "runtime".into(),
                default_model: "test-web-default".into(),
                ..Default::default()
            };
            let info = provider_info_from(wire);
            assert_eq!(info.transport, d::ProviderTransport::Web);
            assert_eq!(provider_info_from(provider_info_to(info.clone())), info);
        }
    }

    #[test]
    fn provider_session_enums_and_error_codes_roundtrip_cleanly() {
        for mode in [d::SessionMode::Chat, d::SessionMode::Temporary] {
            let wire = session_mode_to(mode);
            assert_eq!(session_mode_from(wire).unwrap(), mode);
            assert_eq!(session_mode_filter(wire).unwrap(), Some(mode));
        }
        assert_eq!(
            session_mode_from(pb::ProviderSessionMode::Unspecified as i32).unwrap(),
            d::SessionMode::Chat
        );
        assert_eq!(
            session_mode_filter(pb::ProviderSessionMode::Unspecified as i32).unwrap(),
            None
        );
        assert!(session_mode_from(999).is_err());

        for state in [
            d::SessionState::Ready,
            d::SessionState::Running,
            d::SessionState::Closed,
            d::SessionState::Deleted,
            d::SessionState::Invalidated,
            d::SessionState::OutcomeUnknown,
            d::SessionState::AwaitingHuman,
            d::SessionState::CleanupPending,
        ] {
            let wire = session_state_to(state);
            assert_eq!(session_state_from(wire).unwrap(), state);
            assert_eq!(session_state_filter(wire).unwrap(), Some(state));
        }
        assert!(session_state_from(pb::ProviderSessionState::Unspecified as i32).is_err());

        let err = ServiceError::session_unavailable("resume", "tab gone");
        let wire_err = error_to(err);
        assert_eq!(
            wire_err.code,
            pb::ErrorCode::ProviderSessionUnavailable as i32
        );
        assert_eq!(wire_err.grpc_code, tonic::Code::FailedPrecondition as i32);
        let back_err = error_from(wire_err);
        assert_eq!(back_err.code, d::ErrorCode::SessionUnavailable);
        assert_eq!(back_err.stage, "resume");
    }

    #[test]
    fn account_view_mode_codec_and_session_status_json_roundtrip() {
        assert_eq!(
            account_view_mode_from_headless(Some(true)),
            pb::AccountViewMode::Hidden as i32
        );
        assert_eq!(
            account_view_mode_from_headless(Some(false)),
            pb::AccountViewMode::Visible as i32
        );
        assert_eq!(
            account_view_mode_from_headless(None),
            pb::AccountViewMode::Unspecified as i32
        );
        assert!(account_view_mode_to_headless(pb::AccountViewMode::Hidden as i32).unwrap());
        assert!(!account_view_mode_to_headless(pb::AccountViewMode::Visible as i32).unwrap());
        assert!(account_view_mode_to_headless(pb::AccountViewMode::Unspecified as i32).is_err());
        assert!(account_view_mode_to_headless(999).is_err());

        assert_eq!(
            account_view_mode_parse("hidden").unwrap(),
            pb::AccountViewMode::Hidden as i32
        );
        assert_eq!(
            account_view_mode_parse("visible").unwrap(),
            pb::AccountViewMode::Visible as i32
        );
        assert!(account_view_mode_parse("headless").is_err());

        let record = d::BrowserStatusRecord {
            account_id: "default".into(),
            provider_id: "gemini-web".into(),
            connected: true,
            headless: Some(false),
            ..Default::default()
        };
        let wire = account_session_status_to(record);
        assert_eq!(wire.view_mode, pb::AccountViewMode::Visible as i32);
        let json = account_session_status_json(wire);
        assert_eq!(json["view_mode"], "visible");
        assert_eq!(json["account_id"], "default");
        assert!(json.get("headless").is_none());
    }

    #[test]
    fn provider_info_roundtrip_preserves_native_tools_context_window_and_first_byte_timeout() {
        let original = ProviderInfo {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            version: "v1".into(),
            transport: d::ProviderTransport::Api,
            kind: "openai_compat".into(),
            source: "runtime".into(),
            endpoint: Some("https://api.deepseek.com/v1".into()),
            default_model: "deepseek-chat".into(),
            capabilities: crate::provider::ProviderCapabilities {
                native_tools: true,
                streaming: true,
                reasoning: true,
                inline_first_turn_prompt: true,
                ..Default::default()
            },
            auth_mode: d::AuthMode::ApiKey,
            preset: Some("deepseek".into()),
            context_window: Some(128_000),
            warnings: vec!["env key missing".into()],
            inline_prompt_chars: 4096,
            allow_anonymous: true,
            first_byte_timeout_secs: Some(45),
        };
        let wire = provider_info_to(original.clone());
        assert_eq!(wire.first_byte_timeout_secs, Some(45));
        assert_eq!(wire.context_window, Some(128_000));
        assert_eq!(wire.inline_prompt_chars, Some(4096));
        assert!(wire.allow_anonymous);
        assert!(wire.capabilities.as_ref().unwrap().native_tools);
        assert!(wire.capabilities.as_ref().unwrap().inline_first_turn_prompt);

        let decoded = provider_info_from(wire);
        assert_eq!(decoded, original);
    }
}
