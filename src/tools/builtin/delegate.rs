//! `delegate` ToolPack: single unified `spawn_agent` backed by the [`SubagentRunner`] trait.
//!
//! Enforces strict separation of concerns:
//! - The model chooses only the role (`mode`), short title (`label`), self-contained `task`,
//!   and optional workspace-relative `scope` prefixes (for `mode = "edit"`).
//! - Provider/account/model/thinking routing is controlled exclusively by the human user
//!   via `/subagent` (`<VOLVOXCODE_HOME>/settings.json`).
//! - Mode-aware concurrency: `explore` & `review` run in parallel; `edit` with disjoint `scope`
//!   prefixes runs in scoped parallel; unscoped `edit` and `verify` run sequentially.
//! - Automatic `ctx.record_relative_changes(&outcome.files_changed)` so the parent session tracks
//!   mutated files and invalidates stale `read_file` cache entries.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::cancel::CancelToken;
use crate::agent::sandbox::fs_jail::protected_scope_root;
use crate::tools::{
    catalog, Concurrency, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

/// Orthogonal subagent roles governing permissions, sandbox attenuation, concurrency,
/// and user-configured provider/model routing:
/// - `explore`: fast read-only codebase & web/doc exploration (runs in parallel).
/// - `review`: deep read-only code review, security/concurrency audit, or architecture consultation (runs in parallel).
/// - `verify`: test, build, and lint execution + failure triage without editing source files (runs sequentially).
/// - `edit`: closed-loop implementation/refactoring (read + edit + shell); parallel across disjoint `scope`s, sequential otherwise.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    Explore,
    Review,
    Verify,
    Edit,
}

impl SubagentMode {
    pub const ALL: [Self; 4] = [Self::Explore, Self::Review, Self::Verify, Self::Edit];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "explore" => Some(Self::Explore),
            "review" => Some(Self::Review),
            "verify" => Some(Self::Verify),
            "edit" => Some(Self::Edit),
            _ => None,
        }
    }

    /// Strict fail-closed parser for raw JSON tool call arguments (`args["mode"]`).
    /// Returns `None` if `mode` is missing, null, wrong type, or an unknown value.
    pub fn parse_from_json(args: &serde_json::Value) -> Option<Self> {
        let v = args.get("mode")?;
        serde_json::from_value::<Self>(v.clone()).ok()
    }

    pub const fn default_max_steps(self) -> usize {
        match self {
            Self::Explore => 24,
            Self::Review | Self::Verify => 20,
            Self::Edit => 40,
        }
    }

    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::Explore | Self::Review)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::Review => "review",
            Self::Verify => "verify",
            Self::Edit => "edit",
        }
    }

    pub const fn to_proto(self) -> crate::rpc::pb::SubagentMode {
        match self {
            Self::Explore => crate::rpc::pb::SubagentMode::Explore,
            Self::Review => crate::rpc::pb::SubagentMode::Review,
            Self::Verify => crate::rpc::pb::SubagentMode::Verify,
            Self::Edit => crate::rpc::pb::SubagentMode::Edit,
        }
    }

    pub fn from_proto(raw: i32) -> Option<Self> {
        match crate::rpc::pb::SubagentMode::try_from(raw).ok()? {
            crate::rpc::pb::SubagentMode::Explore => Some(Self::Explore),
            crate::rpc::pb::SubagentMode::Review => Some(Self::Review),
            crate::rpc::pb::SubagentMode::Verify => Some(Self::Verify),
            crate::rpc::pb::SubagentMode::Edit => Some(Self::Edit),
            crate::rpc::pb::SubagentMode::Unspecified => None,
        }
    }
}

/// Validates and normalizes `edit` subagent `scope` entries into workspace-relative [`PathBuf`]s.
///
/// Rejects empty entries, absolute paths, `..` traversals, workspace root (`"."`, `"/"`),
/// and protected VCS/agent metadata roots (`.git`, `.volvox`, `.agents`, `.claude`, `.codex`).
pub fn normalize_edit_scope(raw_entries: &[String]) -> Result<Vec<PathBuf>, ToolError> {
    if raw_entries.is_empty() {
        return Err(ToolError::invalid(
            "'scope' must not be empty; omit 'scope' for workspace-wide sequential edit",
        ));
    }
    let mut out = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ToolError::invalid(
                "'scope' entries must not be empty strings",
            ));
        }
        let unified = trimmed.replace('\\', "/");
        if unified.starts_with('/') || Path::new(trimmed).is_absolute() {
            return Err(ToolError::invalid(format!(
                "'scope' entry '{raw}' must be a workspace-relative path, not absolute"
            )));
        }
        let mut normalized = PathBuf::new();
        for comp in Path::new(&unified).components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => normalized.push(seg),
                Component::ParentDir => {
                    return Err(ToolError::invalid(format!(
                        "'scope' entry '{raw}' must not contain '..'"
                    )));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(ToolError::invalid(format!(
                        "'scope' entry '{raw}' must be a workspace-relative path, not absolute"
                    )));
                }
            }
        }
        if normalized.as_os_str().is_empty() {
            return Err(ToolError::invalid(format!(
                "'scope' entry '{raw}' cannot target the entire workspace root; omit 'scope' for workspace-wide sequential edit"
            )));
        }
        if let Some(first) = protected_scope_root(&normalized) {
            return Err(ToolError::invalid(format!(
                "'scope' entry '{raw}' targets protected metadata path '{first}'"
            )));
        }
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// Resolves symlinks along each lexical scope prefix against `workspace_root` and rejects
/// any target that escapes the workspace, resolves to the workspace root itself, or points
/// into protected metadata directories.
pub fn resolve_and_validate_edit_scope(
    raw_entries: &[String],
    workspace_root: &Path,
) -> Result<Vec<PathBuf>, ToolError> {
    let lexical = normalize_edit_scope(raw_entries)?;
    let canon_root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut resolved_out = Vec::with_capacity(lexical.len());
    for rel in lexical {
        let abs = canon_root.join(&rel);
        let mut cursor = abs.as_path();
        let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
        let real = loop {
            if let Ok(c) = std::fs::canonicalize(cursor) {
                let mut combined = c;
                for seg in tail.into_iter().rev() {
                    combined.push(seg);
                }
                break combined;
            }
            match (cursor.parent(), cursor.file_name()) {
                (Some(parent), Some(name)) => {
                    tail.push(name);
                    cursor = parent;
                }
                _ => break abs.clone(),
            }
        };
        let stripped = real.strip_prefix(&canon_root).map_err(|_| {
            ToolError::invalid(format!(
                "'scope' entry '{}' resolves outside the workspace root",
                rel.to_string_lossy()
            ))
        })?;
        if stripped.as_os_str().is_empty() {
            return Err(ToolError::invalid(format!(
                "'scope' entry '{}' resolves to the entire workspace root; omit 'scope' for workspace-wide sequential edit",
                rel.to_string_lossy()
            )));
        }
        if let Some(first) = protected_scope_root(stripped) {
            return Err(ToolError::invalid(format!(
                "'scope' entry '{}' resolves to protected metadata path '{first}'",
                rel.to_string_lossy()
            )));
        }
        let owned = stripped.to_path_buf();
        if !resolved_out.contains(&owned) {
            resolved_out.push(owned);
        }
    }
    Ok(resolved_out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRequest {
    pub task: String,
    pub label: String,
    pub mode: SubagentMode,
    pub max_steps: usize,
    pub scope: Option<Vec<PathBuf>>,
    pub parent_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeSubagentRequest {
    pub agent_id: String,
    pub task: String,
    pub parent_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSubagentMeta {
    pub mode: SubagentMode,
    pub label: String,
    pub scope: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentOutcome {
    pub summary: String,
    pub files_changed: Vec<String>,
    pub trace: Option<Box<crate::agent::events::SubagentTrace>>,
}

/// Runtime port executing an isolated subagent run on behalf of `spawn_agent` and `resume_agent`.
pub trait SubagentRunner: Send + Sync {
    fn run(&self, req: SubagentRequest, cancel: &CancelToken)
        -> Result<SubagentOutcome, ToolError>;

    /// Executes the subagent and notifies `on_files_changed` of any workspace mutations detected
    /// on disk even if the subagent terminates with `Err(...)`, so the parent session can still
    /// invalidate stale `read_file` cache entries.
    fn run_with_change_sink(
        &self,
        req: SubagentRequest,
        cancel: &CancelToken,
        on_files_changed: &(dyn Fn(&[String]) + Send + Sync),
    ) -> Result<SubagentOutcome, ToolError> {
        let outcome = self.run(req, cancel)?;
        if !outcome.files_changed.is_empty() {
            on_files_changed(&outcome.files_changed);
        }
        Ok(outcome)
    }

    fn resume_with_change_sink(
        &self,
        _req: ResumeSubagentRequest,
        _cancel: &CancelToken,
        _on_files_changed: &(dyn Fn(&[String]) + Send + Sync),
    ) -> Result<SubagentOutcome, ToolError> {
        Err(ToolError::unavailable(
            "resume_agent is not supported by this subagent runner",
        ))
    }

    fn inspect_saved(&self, _agent_id: &str) -> Option<SavedSubagentMeta> {
        None
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentArgs {
    /// Subagent role governing permissions, concurrency, and configured model route.
    pub mode: SubagentMode,
    /// Short 2-5 word task title shown in the live tool card (e.g. "Trace auth flow", "Security audit").
    #[schemars(length(min = 1))]
    pub label: String,
    /// Self-contained instructions for the isolated worker (the subagent does not see parent chat history).
    #[schemars(length(min = 1))]
    pub task: String,
    /// Optional workspace-relative directory/file prefixes restricting where `mode = "edit"` may write files
    /// (e.g. `["frontend/"]`, `["crates/tui/"]`). Non-overlapping `edit` scopes in one step run in parallel;
    /// omit for workspace-wide sequential `edit` or non-edit modes.
    pub scope: Option<Vec<String>>,
}

pub struct SpawnAgentTool {
    runner: Option<Arc<dyn SubagentRunner>>,
}

impl SpawnAgentTool {
    pub fn new(runner: Option<Arc<dyn SubagentRunner>>) -> Self {
        Self { runner }
    }
}

impl TypedTool for SpawnAgentTool {
    type Args = SpawnAgentArgs;

    fn meta(&self) -> ToolMeta {
        catalog::SPAWN_AGENT.into()
    }

    fn concurrency_for(&self, args: &SpawnAgentArgs) -> Concurrency {
        match args.mode {
            SubagentMode::Explore | SubagentMode::Review => Concurrency::Parallel,
            SubagentMode::Verify => Concurrency::Sequential,
            SubagentMode::Edit => match args.scope.as_deref() {
                Some(entries) if !entries.is_empty() => match normalize_edit_scope(entries) {
                    Ok(prefixes) if !prefixes.is_empty() => Concurrency::Scoped(prefixes),
                    _ => Concurrency::Sequential,
                },
                _ => Concurrency::Sequential,
            },
        }
    }

    fn run(&self, args: SpawnAgentArgs, ctx: &ToolContext) -> ToolResult {
        let Some(runner) = &self.runner else {
            return Err(ToolError::unavailable(
                "spawn_agent is unavailable in this agent context (worker sub-agents cannot recursively spawn sub-agents)",
            ));
        };
        let label_trimmed = args.label.trim();
        if label_trimmed.is_empty() {
            return Err(ToolError::invalid("'label' must not be empty"));
        }
        let task_trimmed = args.task.trim();
        if task_trimmed.is_empty() {
            return Err(ToolError::invalid("'task' must not be empty"));
        }
        let scope = match args.scope.as_deref() {
            None => None,
            Some([]) => {
                return Err(ToolError::invalid(
                    "'scope' must not be empty; omit 'scope' for workspace-wide sequential edit or non-edit modes",
                ));
            }
            Some(entries) => {
                if args.mode != SubagentMode::Edit {
                    return Err(ToolError::invalid(
                        "'scope' is only valid when mode=\"edit\"",
                    ));
                }
                Some(resolve_and_validate_edit_scope(
                    entries,
                    &ctx.workspace_root,
                )?)
            }
        };
        let label: String = label_trimmed.chars().take(60).collect();

        let outcome = runner.run_with_change_sink(
            SubagentRequest {
                task: task_trimmed.to_owned(),
                label,
                mode: args.mode,
                max_steps: args.mode.default_max_steps(),
                scope,
                parent_call_id: ctx.call_id.clone(),
            },
            &ctx.cancel,
            &|files| ctx.record_relative_changes(files),
        )?;
        let mut resp = ToolResponse::text(outcome.summary);
        resp.subagent_trace = outcome.trace;
        Ok(resp)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeAgentArgs {
    /// Existing subagent ID returned by a prior `spawn_agent` or `resume_agent` call (e.g. "sub_...").
    #[schemars(length(min = 1))]
    pub agent_id: String,
    /// Follow-up instructions to continue the worker's work from its saved conversation state.
    #[schemars(length(min = 1))]
    pub task: String,
}

pub struct ResumeAgentTool {
    runner: Option<Arc<dyn SubagentRunner>>,
}

impl ResumeAgentTool {
    pub fn new(runner: Option<Arc<dyn SubagentRunner>>) -> Self {
        Self { runner }
    }
}

impl TypedTool for ResumeAgentTool {
    type Args = ResumeAgentArgs;

    fn meta(&self) -> ToolMeta {
        catalog::RESUME_AGENT.into()
    }

    fn concurrency_for(&self, args: &ResumeAgentArgs) -> Concurrency {
        let Some(runner) = &self.runner else {
            return Concurrency::Sequential;
        };
        let Some(meta) = runner.inspect_saved(args.agent_id.trim()) else {
            return Concurrency::Sequential;
        };
        match meta.mode {
            SubagentMode::Explore | SubagentMode::Review => Concurrency::Parallel,
            SubagentMode::Verify => Concurrency::Sequential,
            SubagentMode::Edit => match meta.scope {
                Some(prefixes) if !prefixes.is_empty() => Concurrency::Scoped(prefixes),
                _ => Concurrency::Sequential,
            },
        }
    }

    fn run(&self, args: ResumeAgentArgs, ctx: &ToolContext) -> ToolResult {
        let Some(runner) = &self.runner else {
            return Err(ToolError::unavailable(
                "resume_agent is unavailable in this agent context (worker sub-agents cannot recursively spawn or resume sub-agents)",
            ));
        };
        let agent_id = args.agent_id.trim();
        if agent_id.is_empty() {
            return Err(ToolError::invalid("'agent_id' must not be empty"));
        }
        let task = args.task.trim();
        if task.is_empty() {
            return Err(ToolError::invalid("'task' must not be empty"));
        }
        let outcome = runner.resume_with_change_sink(
            ResumeSubagentRequest {
                agent_id: agent_id.to_owned(),
                task: task.to_owned(),
                parent_call_id: ctx.call_id.clone(),
            },
            &ctx.cancel,
            &|files| ctx.record_relative_changes(files),
        )?;
        let mut resp = ToolResponse::text(outcome.summary);
        resp.subagent_trace = outcome.trace;
        Ok(resp)
    }
}
