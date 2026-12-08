use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::{fmt, path::PathBuf};

pub const MAX_ARTIFACT_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_ARTIFACT_LABEL: &str = "100 MiB";
pub const GATEWAY_DEFAULT_MODEL: &str = "volvox-default";
pub const EVENT_BROWSER_SESSION: &str = "browser_session";
pub const EVENT_SUBAGENT_BROWSER_SESSION: &str = "subagent_browser_session";
pub const EVENT_BROWSER_TURN: &str = "browser_turn";

pub fn is_gateway_default_model(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case(GATEWAY_DEFAULT_MODEL)
}

pub fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_artifact_name(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\\', '\0', ':'])
}

pub fn id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Strips Windows extended-length verbatim path prefixes (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) while leaving device/volume paths
/// (`\\?\Volume{...}`), malformed drive-relative verbatim paths (`\\?\C:foo`),
/// and non-Windows paths untouched.
///
/// Rust's `std::fs::canonicalize` always adds `\\?\` on Windows, which breaks
/// Chrome's `--user-data-dir` / `DOM.setFileInputFiles` and leaks `\\?\C:\...`
/// paths into `VOLVOXCODE_HOME`, config files, and the TUI status bar.
pub fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"UNC\\") {
            return PathBuf::from(format!(r"\\{}", &rest[4..]));
        }
        let bytes = rest.as_bytes();
        // Only strip for standard drive-root/absolute paths (`C:` or `C:\...`),
        // not Win32 device/volume namespaces (`\\?\Volume{...}`) or drive-relative
        // forms (`\\?\C:foo`).
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\')
        {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Canonicalizes `path` and removes any Windows `\\?\` verbatim prefix.
pub fn canonicalize_clean(path: &std::path::Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(strip_windows_verbatim_prefix)
}
pub fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    Unauthenticated,
    PermissionDenied,
    Conflict,
    UnsupportedCapability,
    AuthRequired,
    VerificationRequired,
    RateLimited,
    UiContractChanged,
    TransportDisconnected,
    SubmissionOutcomeUnknown,
    UploadFailed,
    MediaDownloadFailed,
    ToolProtocolInvalid,
    WorkspaceConflict,
    Cancelled,
    DeadlineExceeded,
    QueueFull,
    NotFound,
    StorageFailure,
    Internal,
    SessionUnavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ServiceError {
    pub code: ErrorCode,
    #[serde(default)]
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub retry: String,
}

impl ServiceError {
    pub fn new(code: ErrorCode, stage: &str, message: impl Into<String>) -> Self {
        let retry = match code {
            ErrorCode::AuthRequired | ErrorCode::VerificationRequired => "after_human",
            ErrorCode::RateLimited => "after_delay",
            ErrorCode::UiContractChanged => "after_adapter_update",
            ErrorCode::SubmissionOutcomeUnknown => "after_reconcile",
            _ => "never",
        };
        Self {
            code,
            stage: stage.into(),
            message: message.into(),
            retry: retry.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, "validate", message)
    }
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthenticated, "auth", message)
    }
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PermissionDenied, "auth", message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, "state", message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, "lookup", message)
    }
    pub fn session_unavailable(stage: &str, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SessionUnavailable, stage, message)
    }
    pub fn storage(error: impl std::fmt::Display) -> Self {
        Self::new(ErrorCode::StorageFailure, "store", error.to_string())
    }
    pub fn backend(message: String, submitted: bool) -> Self {
        let m = message.to_lowercase();
        let (code, retry) = if m.contains("cancelled") {
            (ErrorCode::Cancelled, "never")
        } else if !submitted && m.starts_with("deadline exceeded") {
            // Preparation diagnostics can include verification=false; that
            // observation must not turn an explicit deadline into an auth error.
            (ErrorCode::DeadlineExceeded, "never")
        } else if m.contains("captcha") || m.contains("verification") || m.contains("robot") {
            (ErrorCode::VerificationRequired, "after_human")
        } else if m.contains("sign in") || m.contains("login") {
            (ErrorCode::AuthRequired, "after_human")
        } else if m.contains("rate limit") || m.contains("quota") || m.contains("too many requests")
        {
            (ErrorCode::RateLimited, "after_delay")
        } else if m.contains("unsupported capability") {
            (ErrorCode::UnsupportedCapability, "never")
        } else if m.contains("ui contract changed") {
            (ErrorCode::UiContractChanged, "after_adapter_update")
        } else if submitted {
            (ErrorCode::SubmissionOutcomeUnknown, "after_reconcile")
        } else if m.contains("deadline") || m.contains("timed out") {
            (ErrorCode::DeadlineExceeded, "never")
        } else {
            (ErrorCode::TransportDisconnected, "after_reconcile")
        };
        Self {
            code,
            stage: if submitted { "submit" } else { "prepare" }.into(),
            message,
            retry: retry.into(),
        }
    }
}
pub type Result<T> = std::result::Result<T, ServiceError>;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Chat,
    Temporary,
}

impl SessionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Temporary => "temporary",
        }
    }

    pub const fn is_temporary(self) -> bool {
        matches!(self, Self::Temporary)
    }

    pub const fn from_temporary(temporary: bool) -> Self {
        if temporary {
            Self::Temporary
        } else {
            Self::Chat
        }
    }
}

impl fmt::Display for SessionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Ready,
    Running,
    Closed,
    Deleted,
    Invalidated,
    OutcomeUnknown,
    AwaitingHuman,
    CleanupPending,
}

impl SessionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Closed => "closed",
            Self::Deleted => "deleted",
            Self::Invalidated => "invalidated",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::AwaitingHuman => "awaiting_human",
            Self::CleanupPending => "cleanup_pending",
        }
    }

    pub const fn is_inactive(self) -> bool {
        matches!(
            self,
            Self::Closed | Self::Deleted | Self::Invalidated | Self::OutcomeUnknown
        )
    }

    pub const fn is_terminated(self) -> bool {
        matches!(self, Self::Closed | Self::Deleted | Self::Invalidated)
    }

    pub const fn is_unavailable_for_temporary_resume(self) -> bool {
        matches!(
            self,
            Self::Closed | Self::Invalidated | Self::CleanupPending
        )
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionRetention {
    #[default]
    Unspecified,
    Ephemeral,
    Retain,
}

impl SessionRetention {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Ephemeral => "ephemeral",
            Self::Retain => "retain",
        }
    }

    pub const fn is_unspecified(&self) -> bool {
        matches!(self, Self::Unspecified)
    }

    pub const fn should_retain_turn(self) -> bool {
        matches!(self, Self::Retain)
    }

    pub const fn should_retain_agent(self, has_workspace_lease: bool) -> bool {
        has_workspace_lease && !matches!(self, Self::Ephemeral)
    }

    pub const fn for_turn(retain: bool) -> Self {
        if retain {
            Self::Retain
        } else {
            Self::Ephemeral
        }
    }
}

impl fmt::Display for SessionRetention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    #[default]
    Function,
    Custom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    #[serde(default)]
    pub kind: ToolKind,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub kind: ToolKind,
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTransport {
    #[default]
    Unspecified,
    Web,
    Api,
}

impl ProviderTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Web => "web",
            Self::Api => "api",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Unspecified,
    Browser,
    ApiKey,
    Optional,
}

impl AuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Browser => "browser",
            Self::ApiKey => "api_key",
            Self::Optional => "optional",
        }
    }
}

pub const DEFAULT_THOUGHTS_RETENTION_DAYS: u32 = 7;
pub const MAX_THOUGHTS_RETENTION_DAYS: u32 = 3650;
pub const DEFAULT_THOUGHTS_PREVIEW_LINES: u8 = 5;

/// A single reasoning unit emitted by a provider, in emission order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThoughtBlock {
    Plain {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    Redacted {
        data: String,
    },
}

impl ThoughtBlock {
    pub fn plain(text: impl Into<String>) -> Self {
        Self::Plain {
            text: text.into(),
            signature: None,
        }
    }

    pub fn plain_text(&self) -> Option<&str> {
        match self {
            Self::Plain { text, .. } => Some(text.as_str()),
            Self::Redacted { .. } => None,
        }
    }

    pub fn estimated_chars(&self) -> usize {
        match self {
            Self::Plain { text, .. } => text.chars().count(),
            Self::Redacted { data } => data.len(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThoughtStatus {
    #[default]
    Available,
    HiddenByProvider,
    Pruned,
    TempStatsOnly,
}

impl ThoughtStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::HiddenByProvider => "hidden_by_provider",
            Self::Pruned => "pruned",
            Self::TempStatsOnly => "temp_stats_only",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "available" => Self::Available,
            "hidden_by_provider" => Self::HiddenByProvider,
            "pruned" => Self::Pruned,
            "temp_stats_only" => Self::TempStatsOnly,
            _ => Self::Available,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StepThought {
    pub status: ThoughtStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ThoughtBlock>,
    pub plain_chars: u64,
    pub redacted_count: u32,
    pub redacted_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

impl StepThought {
    pub fn from_blocks_and_tokens(blocks: Vec<ThoughtBlock>, tokens: Option<u64>) -> Option<Self> {
        let mut plain_chars = 0u64;
        let mut redacted_count = 0u32;
        let mut redacted_bytes = 0u64;
        let filtered: Vec<ThoughtBlock> = blocks
            .into_iter()
            .filter(|b| match b {
                ThoughtBlock::Plain { text, signature } => {
                    !text.is_empty() || signature.as_deref().is_some_and(|s| !s.is_empty())
                }
                ThoughtBlock::Redacted { data } => !data.is_empty(),
            })
            .collect();
        for b in &filtered {
            match b {
                ThoughtBlock::Plain { text, .. } => {
                    plain_chars = plain_chars.saturating_add(text.chars().count() as u64);
                }
                ThoughtBlock::Redacted { data } => {
                    redacted_count = redacted_count.saturating_add(1);
                    redacted_bytes = redacted_bytes.saturating_add(data.len() as u64);
                }
            }
        }
        let has_tokens = tokens.is_some_and(|t| t > 0);
        if filtered.is_empty() && !has_tokens {
            return None;
        }
        let status = if filtered.is_empty() {
            ThoughtStatus::HiddenByProvider
        } else {
            ThoughtStatus::Available
        };
        Some(Self {
            status,
            blocks: filtered,
            plain_chars,
            redacted_count,
            redacted_bytes,
            tokens: tokens.filter(|&t| t > 0),
        })
    }

    pub fn into_temp_stats_only(mut self) -> Self {
        self.status = ThoughtStatus::TempStatsOnly;
        self.blocks.clear();
        self
    }

    pub fn prune_raw(&mut self) -> bool {
        if self.status != ThoughtStatus::Available && self.blocks.is_empty() {
            return false;
        }
        self.blocks.clear();
        if self.status == ThoughtStatus::Available {
            self.status = ThoughtStatus::Pruned;
        }
        true
    }

    pub fn plain_text_joined(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let ThoughtBlock::Plain { text, .. } = block {
                if !text.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StepTiming {
    pub thinking_ms: u64,
    pub answer_ms: u64,
    pub tools_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThoughtsDisplayMode {
    #[default]
    Minimal,
    Preview,
    Expanded,
    Off,
}

impl ThoughtsDisplayMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Preview => "preview",
            Self::Expanded => "expanded",
            Self::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Minimal => "Minimal",
            Self::Preview => "Preview",
            Self::Expanded => "Expanded",
            Self::Off => "Off",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" | "min" | "simple" | "1line" => Some(Self::Minimal),
            "preview" | "compact" | "rolling" => Some(Self::Preview),
            "expanded" | "expand" | "full" | "on" => Some(Self::Expanded),
            "off" | "hide" | "hidden" | "none" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn cycle(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Minimal, true) | (Self::Expanded, false) => Self::Preview,
            (Self::Preview, true) | (Self::Off, false) => Self::Expanded,
            (Self::Expanded, true) | (Self::Minimal, false) => Self::Off,
            (Self::Off, true) | (Self::Preview, false) => Self::Minimal,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThoughtsConfig {
    pub display: ThoughtsDisplayMode,
    /// Days to retain raw thought blocks (default 7; 0 = unlimited; 1..=3650 = N days).
    pub retention_days: u32,
    /// Number of rolling lines shown in `Preview` mode (2..=12, default 5).
    pub live_preview_lines: u8,
}

impl Default for ThoughtsConfig {
    fn default() -> Self {
        Self {
            display: ThoughtsDisplayMode::Minimal,
            retention_days: DEFAULT_THOUGHTS_RETENTION_DAYS,
            live_preview_lines: DEFAULT_THOUGHTS_PREVIEW_LINES,
        }
    }
}

impl ThoughtsConfig {
    pub fn normalized(mut self) -> Self {
        if self.retention_days > 0 {
            self.retention_days = self.retention_days.clamp(1, MAX_THOUGHTS_RETENTION_DAYS);
        }
        self.live_preview_lines = self.live_preview_lines.clamp(2, 12);
        self
    }

    pub fn retention_label(&self) -> String {
        if self.retention_days == 0 {
            "unlimited".into()
        } else {
            format!("{}d", self.retention_days)
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ListThoughtsFilter {
    pub conversation_id: Option<String>,
    pub workspace: Option<String>,
    pub model: Option<String>,
    pub query: Option<String>,
    pub days: Option<u32>,
    pub only_outliers: bool,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThoughtSummaryRecord {
    pub id: String,
    pub conversation_id: String,
    pub agent_id: String,
    pub step: u32,
    pub workspace: String,
    pub provider: String,
    pub account_id: String,
    pub model: String,
    pub thinking_level: String,
    pub chat_only: bool,
    pub temp_chat: bool,
    pub status: ThoughtStatus,
    pub task_preview: String,
    pub context_summary: String,
    pub tools_called: Vec<String>,
    pub had_tool_error: bool,
    pub had_retry: bool,
    pub plain_chars: u64,
    pub redacted_count: u32,
    pub redacted_bytes: u64,
    pub reasoning_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub timing: StepTiming,
    pub snippet: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThoughtDetailRecord {
    pub summary: ThoughtSummaryRecord,
    pub blocks: Vec<ThoughtBlock>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ModelThoughtStatsRecord {
    pub model: String,
    pub thinking_level: String,
    pub steps: u64,
    pub reasoning_tokens: u64,
    pub output_tokens: u64,
    pub thinking_ms: u64,
    pub answer_ms: u64,
    pub tools_ms: u64,
    pub redacted_steps: u64,
    pub friction_steps: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThoughtStatsRecord {
    pub turns: u64,
    pub steps: u64,
    pub temp_turns: u64,
    pub reasoning_tokens: u64,
    pub output_tokens: u64,
    pub thinking_ms: u64,
    pub answer_ms: u64,
    pub tools_ms: u64,
    pub redacted_steps: u64,
    pub redacted_blocks: u64,
    pub redacted_bytes: u64,
    pub friction_steps: u64,
    pub friction_reasoning_tokens: u64,
    pub retention_days: u32,
    pub by_model: Vec<ModelThoughtStatsRecord>,
    pub top_outliers: Vec<ThoughtSummaryRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PruneThoughtsResultRecord {
    pub effective_days: u32,
    pub eligible_steps: u64,
    pub pruned_steps: u64,
    pub reclaimed_bytes: u64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text { text: String },
    ToolCall { call: ToolCall },
    ToolResult { call_id: String, content: String },
    Artifact { artifact_id: String },
    Thought { thought: ThoughtBlock },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            blocks: vec![Block::Text { text: text.into() }],
        }
    }
}

pub const DEFAULT_ACCOUNT_ID: &str = "gemini";

pub fn default_account() -> String {
    DEFAULT_ACCOUNT_ID.into()
}
fn default_timeout() -> u64 {
    120
}

pub fn max_turn_timeout_secs(idle_timeout_secs: u64) -> u64 {
    let base = idle_timeout_secs.max(1);
    if base >= 30 {
        base.saturating_mul(15).max(1800)
    } else {
        base.saturating_mul(5)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Unspecified,
    Auto,
    None,
    Required,
    Function {
        name: String,
    },
    Unsupported(Value),
}

impl ToolChoice {
    pub fn from_value(value: Value) -> Self {
        match &value {
            Value::Null => Self::Unspecified,
            Value::String(s) => match s.as_str() {
                "auto" => Self::Auto,
                "none" => Self::None,
                "required" => Self::Required,
                _ => Self::Unsupported(value),
            },
            Value::Object(map) => {
                if let Some(name) = map
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    Self::Function {
                        name: name.to_owned(),
                    }
                } else {
                    Self::Unsupported(value)
                }
            }
            _ => Self::Unsupported(value),
        }
    }

    pub fn to_wire_value(&self) -> Value {
        match self {
            Self::Unspecified => Value::Null,
            Self::Auto => Value::String("auto".into()),
            Self::None => Value::String("none".into()),
            Self::Required => Value::String("required".into()),
            Self::Function { name } => serde_json::json!({"function": {"name": name}}),
            Self::Unsupported(value) => value.clone(),
        }
    }

    pub fn function_name(&self) -> Option<&str> {
        match self {
            Self::Function { name } => Some(name.as_str()),
            _ => None,
        }
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }

    pub fn requires_declared_tools(&self) -> bool {
        matches!(self, Self::Required | Self::Function { .. })
    }
}

impl Serialize for ToolChoice {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.to_wire_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolChoice {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::from_value)
    }
}

impl fmt::Display for ToolChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_wire_value())
    }
}

impl PartialEq<&str> for ToolChoice {
    fn eq(&self, other: &&str) -> bool {
        matches!(
            (self, *other),
            (Self::Auto, "auto") | (Self::None, "none") | (Self::Required, "required")
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    /// Empty means "use the host's active account" (resolved at admission).
    #[serde(default)]
    pub account_id: String,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    #[serde(default)]
    pub tool_choice: ToolChoice,
    #[serde(default = "default_parallel")]
    pub parallel_tool_calls: bool,
    #[serde(default)]
    pub output_token_hint: Option<u64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub mode: SessionMode,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub ephemeral_artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub generate_image: bool,
    #[serde(default)]
    pub retention: SessionRetention,
    #[serde(default)]
    pub reuse_scope: Option<String>,
    #[serde(skip)]
    pub omit_tool_contract: bool,
}

fn default_parallel() -> bool {
    true
}

impl TurnRequest {
    pub fn text(prompt: impl Into<String>) -> Self {
        Self {
            session_id: None,
            account_id: String::new(),
            messages: vec![Message::user(prompt)],
            tools: vec![],
            tool_choice: ToolChoice::Unspecified,
            parallel_tool_calls: true,
            output_token_hint: None,
            model: None,
            thinking: None,
            mode: SessionMode::Chat,
            artifacts: vec![],
            ephemeral_artifacts: vec![],
            temperature: None,
            top_p: None,
            stop: vec![],
            response_format: None,
            timeout_secs: 120,
            idempotency_key: None,
            generate_image: false,
            retention: SessionRetention::Ephemeral,
            reuse_scope: None,
            omit_tool_contract: false,
        }
    }

    pub fn has_sampling_or_format_params(&self) -> bool {
        self.temperature.is_some()
            || self.top_p.is_some()
            || !self.stop.is_empty()
            || self.response_format.is_some()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnResult {
    pub session_id: String,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub artifacts: Vec<String>,
    pub model: Option<String>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thoughts: Vec<ThoughtBlock>,
    #[serde(default)]
    pub timing: StepTiming,
}

pub fn default_provider() -> String {
    "gemini-web".into()
}

fn default_browser_managed() -> bool {
    true
}

fn path_is_empty(path: &std::path::Path) -> bool {
    path.as_os_str().is_empty()
}

/// Chrome profile configuration owned exclusively by one Web Account
/// (1 Account = 1 Profile = 1 CDP Port, launched lazily on demand).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountBrowser {
    /// Dedicated CDP port owned by this account.
    /// Managed accounts receive a unique port allocated from `DEFAULT_CDP_PORT` (9222, 9223, ...).
    /// Externally attached accounts use the attached Chrome's port.
    pub port: u16,
    /// Chrome `--user-data-dir`. Managed default: `<VOLVOXCODE_HOME>/profiles/<account_id>`.
    /// Omitted on disk in `accounts.json` for standard managed profiles and resolved dynamically.
    #[serde(default, skip_serializing_if = "path_is_empty")]
    pub user_data_dir: PathBuf,
    /// Optional Chrome `--profile-directory`. Always `None` ("Default") for managed profiles;
    /// populated only when explicitly attached to an external Chrome instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_directory: Option<String>,
    /// `true` = managed by volvoxcode (launched lazily, closed on shutdown/delete/mode-switch).
    /// `false` = externally launched Chrome attached via `AttachBrowser`.
    #[serde(default = "default_browser_managed")]
    pub managed: bool,
}

impl AccountBrowser {
    pub fn managed(account_id: &str, port: u16) -> Self {
        Self {
            port,
            user_data_dir: crate::browser_host::account_profile_dir(account_id),
            profile_directory: None,
            managed: true,
        }
    }

    pub fn external(port: u16, user_data_dir: PathBuf, profile_directory: Option<String>) -> Self {
        Self {
            port,
            user_data_dir,
            profile_directory,
            managed: false,
        }
    }

    pub fn effective_port(&self) -> u16 {
        if self.port > 0 {
            self.port
        } else {
            crate::browser_host::DEFAULT_CDP_PORT
        }
    }

    pub fn is_managed(&self) -> bool {
        self.managed
    }
}

/// One isolated user account inside a provider.
/// - API provider: owns SecretStore credentials (api_key / headers).
/// - Web provider: owns one isolated Chrome `--user-data-dir` (1 profile = 1 login).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub provider: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<AccountBrowser>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_field: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header_names: Vec<String>,
    #[serde(default)]
    pub credentials_configured: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct AccountCredentialsInput {
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub headers: std::collections::BTreeMap<String, String>,
    pub user_field: Option<String>,
    pub clear_api_key: bool,
    pub clear_headers: bool,
}

impl fmt::Debug for AccountCredentialsInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountCredentialsInput")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_env", &self.api_key_env)
            .field(
                "headers",
                &self
                    .headers
                    .keys()
                    .map(|k| (k.as_str(), "[REDACTED]"))
                    .collect::<Vec<_>>(),
            )
            .field("user_field", &self.user_field)
            .field("clear_api_key", &self.clear_api_key)
            .field("clear_headers", &self.clear_headers)
            .finish()
    }
}

impl Account {
    pub fn display_label(&self) -> &str {
        self.label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.identity.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or(&self.id)
    }

    pub fn short_label(&self) -> &str {
        let label = self.display_label();
        label
            .split('@')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(label)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub provider: String,
    pub account_id: String,
    pub mode: SessionMode,
    pub target_id: Option<String>,
    pub remote_url: Option<String>,
    #[serde(default)]
    pub remote_session_id: Option<String>,
    pub history: Vec<Message>,
    #[serde(default)]
    pub state: SessionState,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub tool_digest: String,
    #[serde(default)]
    pub remote_turns: u64,
    #[serde(default = "now_ms")]
    pub last_used: i64,
    #[serde(default)]
    pub reuse_scope: Option<String>,
    #[serde(default)]
    pub transport: ProviderTransport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub provider: String,
    pub state: String,
    pub request: TurnRequest,
    pub result: Option<TurnResult>,
    pub error: Option<ServiceError>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Session {
    pub fn is_inactive(&self) -> bool {
        self.state.is_inactive()
    }

    pub fn can_reopen_closed(&self) -> bool {
        self.state == SessionState::Closed
            && self.mode == SessionMode::Chat
            && (if self.transport == ProviderTransport::Api {
                !self.history.is_empty()
            } else {
                self.remote_url.is_some() || self.remote_session_id.is_some()
            })
    }

    pub fn can_reopen_saved_web_chat(&self) -> bool {
        self.transport != ProviderTransport::Api
            && self.mode == SessionMode::Chat
            && self.remote_turns > 0
            && matches!(
                self.state,
                SessionState::Closed | SessionState::OutcomeUnknown
            )
            && (self.remote_url.is_some() || self.remote_session_id.is_some())
    }

    pub fn can_reopen_live_temp_tab(&self) -> bool {
        self.transport != ProviderTransport::Api
            && self.mode == SessionMode::Temporary
            && self.remote_turns > 0
            && self.state == SessionState::OutcomeUnknown
            && self.target_id.is_some()
    }

    pub fn is_continuable(&self) -> bool {
        self.state == SessionState::Ready
            || self.can_reopen_closed()
            || self.can_reopen_saved_web_chat()
            || self.can_reopen_live_temp_tab()
    }

    pub fn has_remote_handle(&self) -> bool {
        if self.transport == ProviderTransport::Api {
            return !self.history.is_empty();
        }
        match self.mode {
            SessionMode::Temporary => self.target_id.is_some() || self.remote_session_id.is_some(),
            SessionMode::Chat => {
                self.target_id.is_some()
                    || self.remote_url.is_some()
                    || self.remote_session_id.is_some()
            }
        }
    }
}

impl Run {
    pub fn is_active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "queued" | "preparing" | "submitted" | "running"
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub sequence: i64,
    pub run_id: String,
    pub kind: String,
    pub data: Value,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub id: String,
    pub scope: String,
    pub hash: String,
    pub mime: String,
    pub name: String,
    pub size: u64,
    pub origin: String,
    #[serde(default = "now_ms")]
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRequest {
    #[serde(skip)]
    pub environment: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    pub task: String,
    #[serde(default)]
    pub workspace: PathBuf,
    /// Empty means "use the host's active account" (resolved at admission).
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub session_mode: SessionMode,
    #[serde(default)]
    pub no_shell: bool,
    #[serde(default)]
    pub max_steps: usize,
    #[serde(default)]
    pub knowledge: Option<String>,
    #[serde(default)]
    pub mcp_config: Option<PathBuf>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub chat_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_override: Option<crate::agent::sandbox::ExecutionPolicy>,
    #[serde(default, skip_serializing_if = "SessionRetention::is_unspecified")]
    pub session_retention: SessionRetention,
}

impl AgentRequest {
    pub const fn is_temporary(&self) -> bool {
        self.session_mode.is_temporary()
    }
}

fn deserialize_optional_agent_error<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<ServiceError>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawError {
        Structured(ServiceError),
        Message(String),
    }

    Option::<RawError>::deserialize(deserializer).map(|opt| {
        opt.map(|raw| match raw {
            RawError::Structured(err) => err,
            RawError::Message(msg) => ServiceError::new(ErrorCode::Internal, "agent", msg),
        })
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRecord {
    pub id: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub state: String,
    pub request: AgentRequest,
    #[serde(default)]
    pub result: Option<crate::agent::AgentRunResult>,
    #[serde(default, deserialize_with = "deserialize_optional_agent_error")]
    pub error: Option<ServiceError>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

impl AgentRecord {
    pub fn is_active(&self) -> bool {
        matches!(self.state.as_str(), "running" | "queued")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartedAgent {
    pub id: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default)]
    pub seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationSummary {
    pub id: String,
    pub latest_agent_id: String,
    pub workspace: PathBuf,
    pub account_id: String,
    pub state: String,
    #[serde(default)]
    pub session_mode: SessionMode,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub turn_count: u32,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub chat_only: bool,
}

impl ConversationSummary {
    pub const fn is_temporary(&self) -> bool {
        self.session_mode.is_temporary()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationRecord {
    pub summary: ConversationSummary,
    pub turns: Vec<AgentRecord>,
}

impl ConversationRecord {
    /// Builds a conversation record from its turns, sorting them chronologically
    /// and deriving the summary from a single source of truth.
    pub fn from_turns(id: impl Into<String>, mut turns: Vec<AgentRecord>) -> Option<Self> {
        turns.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let first = turns.first()?;
        let latest = turns.last()?;
        let created_at = turns.iter().map(|t| t.created_at).min().unwrap_or(0);
        let updated_at = turns
            .iter()
            .map(|t| t.updated_at.max(t.created_at))
            .max()
            .unwrap_or(0);
        let session_mode = if turns.iter().any(|t| t.request.is_temporary()) {
            SessionMode::Temporary
        } else {
            SessionMode::Chat
        };
        let account_id = if latest.request.account_id.is_empty() {
            default_account()
        } else {
            latest.request.account_id.clone()
        };
        let summary = ConversationSummary {
            id: id.into(),
            latest_agent_id: latest.id.clone(),
            workspace: latest.request.workspace.clone(),
            account_id,
            state: latest.state.clone(),
            session_mode,
            title: first.request.task.clone(),
            turn_count: u32::try_from(turns.len()).unwrap_or(u32::MAX),
            created_at,
            updated_at,
            model: latest.request.model.clone(),
            thinking: latest.request.thinking.clone(),
            chat_only: latest.request.chat_only,
        };
        Some(Self { summary, turns })
    }

    pub fn latest_turn(&self) -> Option<&AgentRecord> {
        self.turns.last()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LoginStatus {
    pub state: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ModelOption {
    pub index: usize,
    pub mode_id: String,
    pub label: String,
    pub sublabel: String,
    pub selected: bool,
    pub locked: bool,
    pub rate_limit_reset: Option<String>,
}

impl ModelOption {
    pub fn display_name(&self) -> &str {
        if self.label.is_empty() {
            &self.sublabel
        } else {
            &self.label
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThinkingOption {
    pub index: usize,
    pub level: String,
    pub label: String,
    pub sublabel: String,
    pub selected: bool,
    pub locked: bool,
    pub rate_limit_reset: Option<String>,
}

impl ThinkingOption {
    pub fn display_name(&self) -> &str {
        &self.label
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ModelCatalogRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    pub checked_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_in: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temporary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploads: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notebooks: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_tools: Option<bool>,
    pub models: Vec<ModelOption>,
    pub thinking: Vec<ThinkingOption>,
    pub model_thinking: std::collections::BTreeMap<String, Vec<ThinkingOption>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebUsageLimit {
    pub label: String,
    pub used: Option<String>,
    pub remaining: Option<String>,
    pub limit: Option<String>,
    pub reset: Option<String>,
    pub status: String,
    pub detail: String,
    pub used_percent: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebUsageReport {
    pub account_id: String,
    pub server_id: String,
    pub checked_at: i64,
    pub plan: Option<String>,
    pub limits: Vec<WebUsageLimit>,
    pub notice: String,
    pub updated_label: String,
    pub timezone: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuotaLine {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ApiQuotaReport {
    pub provider_id: String,
    pub account_id: String,
    pub server_id: String,
    pub lines: Vec<QuotaLine>,
    pub note: Option<String>,
    pub checked_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WebHistoryCleanupState {
    pub account_id: String,
    pub state: String,
    pub deleted: u32,
    pub error: String,
    pub started_at: i64,
    pub updated_at: i64,
}

impl WebHistoryCleanupState {
    pub fn idle(account: &str) -> Self {
        Self {
            account_id: account.into(),
            state: "idle".into(),
            deleted: 0,
            error: String::new(),
            started_at: 0,
            updated_at: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state.as_str(), "pending" | "running")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ChatCleanupSummary {
    pub pending: u32,
    pub running: u32,
    pub failed: u32,
    pub completed: u32,
    pub unmapped: u32,
    pub last_error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserStatusRecord {
    pub account_id: String,
    pub provider_id: String,
    pub active_in_browser: bool,
    pub connected: bool,
    pub endpoint: String,
    pub browser: Option<String>,
    pub user_data_dir: PathBuf,
    pub profile_directory: Option<String>,
    pub profile_matches: Option<bool>,
    pub headless: Option<bool>,
    pub owned_sessions: u64,
    pub last_verified_sign_in: Option<bool>,
    pub checked_at: Option<i64>,
    pub login: Option<LoginStatus>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UsageSummary {
    pub queued: u64,
    pub running: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    pub completed: u64,
    pub submitted_chars: u64,
    pub reused_turns: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScopedUsageSummary {
    pub provider: String,
    pub account_id: Option<String>,
    pub usage: UsageSummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TurnSummaryRecord {
    pub id: String,
    pub provider: String,
    pub account_id: String,
    pub model: Option<String>,
    pub state: String,
    pub input_chars: u64,
    pub output_chars: u64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PruneSummary {
    pub expired_cache: u64,
    pub runs: u64,
    pub artifacts: u64,
    pub blob_bytes_reclaimed: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CacheStats {
    pub retention_days: u32,
    pub blob_bytes: u64,
    /// Total bytes across temporary staging directories (`uploads/`, `media/`, `blobs/.tmp`),
    /// including active staging; reduced by reclaimed directories when `pruned` is true.
    pub temporary_bytes: u64,
    pub reclaimable_bytes: u64,
    pub reclaimed_bytes: u64,
    pub eligible_artifacts: u64,
    /// Count of reclaimable temporary staging directories eligible for cleanup.
    pub temporary_entries: u64,
    pub orphan_blobs: u64,
    pub expired_cache: u64,
    pub last_cleanup: i64,
    pub pruned: bool,
    pub busy: bool,
    pub pruned_events: u64,
    pub compacted_turns: u64,
    pub pruned_thoughts: u64,
    pub thoughts_retention_days: u32,
    pub pruned_worktrees: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteTurnRef {
    pub server_id: String,
    pub idempotency_key: String,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WebHistoryScope {
    pub started_at: i64,
    pub local_cutoff: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RuntimeSelection {
    pub model: Option<String>,
    pub thinking: Option<String>,
}

#[cfg(test)]
mod path_tests {
    use super::strip_windows_verbatim_prefix;
    use std::path::PathBuf;

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_unc_and_edge_cases() {
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\egnes\.volvoxcode")),
            PathBuf::from(r"C:\Users\egnes\.volvoxcode")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\C:")),
            PathBuf::from(r"C:")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\C:foo")),
            PathBuf::from(r"\\?\C:foo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\volvoxcode")),
            PathBuf::from(r"\\server\share\volvoxcode")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\unc\server\share\volvoxcode")),
            PathBuf::from(r"\\server\share\volvoxcode")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"\\?\Volume{1234-5678}\data")),
            PathBuf::from(r"\\?\Volume{1234-5678}\data")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from(r"C:\Users\egnes")),
            PathBuf::from(r"C:\Users\egnes")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(PathBuf::from("/home/egnes/.volvoxcode")),
            PathBuf::from("/home/egnes/.volvoxcode")
        );
    }
}
