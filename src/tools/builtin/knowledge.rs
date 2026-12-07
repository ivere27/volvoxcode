//! `knowledge` ToolPack: `search_knowledge`, `save_note`, `list_notes`.

use schemars::JsonSchema;
use serde::Deserialize;

use crate::rpc::pb;
use crate::store::Store;
use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

// ----------------------------------------------------------------------------
// search_knowledge
// ----------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchKnowledgeArgs {
    /// Search query keywords.
    #[schemars(length(min = 1))]
    pub query: String,
    /// Optional specific knowledge source (defaults to this workspace's notes).
    pub source: Option<String>,
    /// Max excerpts to return (default 8, clamped to 1..=50).
    pub limit: Option<u64>,
}

pub struct SearchKnowledgeTool {
    store: Store,
    workspace_id: String,
}

impl SearchKnowledgeTool {
    pub fn new(store: Store, workspace_id: impl Into<String>) -> Self {
        Self {
            store,
            workspace_id: workspace_id.into(),
        }
    }
}

impl TypedTool for SearchKnowledgeTool {
    type Args = SearchKnowledgeArgs;

    fn meta(&self) -> ToolMeta {
        catalog::SEARCH_KNOWLEDGE.into()
    }

    fn run(&self, args: SearchKnowledgeArgs, _ctx: &ToolContext) -> ToolResult {
        let query = args.query.trim();
        if query.is_empty() {
            return Err(ToolError::invalid("'query' must not be empty"));
        }
        let default_source = format!("ws:{}:notes", self.workspace_id);
        let source = match args.source.as_deref() {
            Some(src) if !src.trim().is_empty() => {
                let trimmed = src.trim();
                if let Some(rest) = trimmed.strip_prefix("ws:") {
                    let target_ws = rest.split(':').next().unwrap_or("");
                    if target_ws != self.workspace_id {
                        return Err(ToolError::denied(format!(
                            "cannot search knowledge belonging to workspace '{target_ws}'"
                        )));
                    }
                }
                Some(trimmed)
            }
            _ => Some(default_source.as_str()),
        };
        let limit = args.limit.unwrap_or(8).clamp(1, 50) as usize;
        let excerpts = crate::knowledge::query(&self.store, query, source, limit)
            .map_err(|e| ToolError::exec(e.message))?;
        if excerpts.is_empty() {
            return Ok(ToolResponse::text("No matching knowledge excerpts found."));
        }
        let formatted: Vec<String> = excerpts
            .into_iter()
            .map(|e| format!("{}:\n{}", e.citation, e.text))
            .collect();
        Ok(ToolResponse::text(formatted.join("\n\n---\n\n")))
    }
}

// ----------------------------------------------------------------------------
// save_note
// ----------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveNoteArgs {
    /// URL/filename-safe identifier (e.g. 'project-decisions').
    pub slug: String,
    /// Human-readable title.
    pub title: Option<String>,
    /// Markdown body.
    pub content: String,
    /// Optional note tags.
    pub tags: Option<Vec<String>>,
}

pub struct SaveNoteTool {
    store: Store,
    workspace_id: String,
}

impl SaveNoteTool {
    pub fn new(store: Store, workspace_id: impl Into<String>) -> Self {
        Self {
            store,
            workspace_id: workspace_id.into(),
        }
    }
}

impl TypedTool for SaveNoteTool {
    type Args = SaveNoteArgs;

    fn meta(&self) -> ToolMeta {
        catalog::SAVE_NOTE.into()
    }

    fn run(&self, args: SaveNoteArgs, _ctx: &ToolContext) -> ToolResult {
        let saved = self
            .store
            .save_note(pb::SaveNoteRequest {
                workspace_id: self.workspace_id.clone(),
                slug: args.slug,
                title: args.title.unwrap_or_default(),
                content: args.content,
                tags: args.tags.unwrap_or_default(),
            })
            .map_err(|e| ToolError::exec(e.message))?;
        Ok(ToolResponse::text(format!(
            "Saved note '{}' (slug: {}) in workspace {}",
            saved.title, saved.slug, saved.workspace_id
        )))
    }
}

// ----------------------------------------------------------------------------
// list_notes
// ----------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListNotesArgs {}

pub struct ListNotesTool {
    store: Store,
    workspace_id: String,
}

impl ListNotesTool {
    pub fn new(store: Store, workspace_id: impl Into<String>) -> Self {
        Self {
            store,
            workspace_id: workspace_id.into(),
        }
    }
}

impl TypedTool for ListNotesTool {
    type Args = ListNotesArgs;

    fn meta(&self) -> ToolMeta {
        catalog::LIST_NOTES.into()
    }

    fn run(&self, _args: ListNotesArgs, _ctx: &ToolContext) -> ToolResult {
        let notes = self
            .store
            .list_notes(&self.workspace_id)
            .map_err(|e| ToolError::exec(e.message))?;
        if notes.is_empty() {
            return Ok(ToolResponse::text("No notes saved in this workspace."));
        }
        let lines: Vec<String> = notes
            .into_iter()
            .map(|n| format!("- {} ({}) tags={:?}", n.slug, n.title, n.tags))
            .collect();
        Ok(ToolResponse::text(lines.join("\n")))
    }
}
