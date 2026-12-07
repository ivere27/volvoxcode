use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WebFetchFormat {
    #[default]
    Text,
    Raw,
}

impl WebFetchFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Raw => "raw",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WebFetchArgs {
    /// Public HTTP or HTTPS URL to fetch.
    #[schemars(length(min = 1))]
    pub url: String,
    /// Output format: 'text' (default, clean text/Markdown from HTML) or 'raw' (unparsed body).
    pub format: Option<WebFetchFormat>,
    /// Maximum characters to return (default 12000, range 200..16000).
    #[schemars(range(min = 200, max = 16000))]
    pub max_chars: Option<u64>,
}

/// Workspace-local direct HTTP/HTTPS fetch honoring active `ExecutionPolicy`.
pub struct WebFetchTool;

impl TypedTool for WebFetchTool {
    type Args = WebFetchArgs;

    fn meta(&self) -> ToolMeta {
        catalog::WEB_FETCH.into()
    }

    fn run(&self, args: WebFetchArgs, ctx: &ToolContext) -> ToolResult {
        let policy = ctx.execution_policy.snapshot();
        crate::web::validate_url_with_policy_sync(&args.url, &policy).map_err(ToolError::denied)?;

        let format = args.format.unwrap_or_default().as_str();
        let max_chars = args
            .max_chars
            .map(|n| n as usize)
            .unwrap_or(crate::web::DEFAULT_WEB_MAX_CHARS);
        let text = crate::web::web_fetch_with_execution_policy(
            &args.url,
            format,
            max_chars,
            &policy,
            &ctx.cancel,
        )
        .map_err(|msg| classify_web_fetch_error(msg, ctx.is_cancelled()))?;
        Ok(ToolResponse::text(text))
    }
}

fn classify_web_fetch_error(msg: String, is_cancelled: bool) -> ToolError {
    if is_cancelled || msg.to_ascii_lowercase().contains("cancelled") {
        return ToolError::cancelled(msg);
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("denied")
        || lower.contains("blocked")
        || lower.contains("escalation")
        || lower.contains("private/local")
        || lower.contains("not allowed")
        || lower.contains("disallowed")
        || lower.contains("disabled")
        || lower.contains("metadata")
    {
        ToolError::denied(msg)
    } else {
        ToolError::exec(msg)
    }
}
