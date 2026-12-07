use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

use super::{BrowserFetchRequest, BrowserRuntime};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserFetchArgs {
    /// Public HTTP or HTTPS URL to open in Chrome.
    #[schemars(length(min = 1))]
    pub url: String,
    /// Optional browser account ID (defaults to the active agent account).
    #[schemars(length(min = 1))]
    pub account_id: Option<String>,
    /// Extra milliseconds to wait after load completes for JS rendering (default 1000, max 10000).
    #[schemars(range(min = 0, max = 10000))]
    pub wait_ms: Option<u64>,
    /// Maximum characters to return (default 12000, range 200..16000).
    #[schemars(range(min = 200, max = 16000))]
    pub max_chars: Option<u64>,
}

/// Stateless Chrome CDP tab fetch.
pub struct BrowserFetchTool {
    runtime: Option<Arc<dyn BrowserRuntime>>,
}

impl BrowserFetchTool {
    pub fn new(runtime: Option<Arc<dyn BrowserRuntime>>) -> Self {
        Self { runtime }
    }
}

impl TypedTool for BrowserFetchTool {
    type Args = BrowserFetchArgs;

    fn meta(&self) -> ToolMeta {
        catalog::BROWSER_FETCH.into()
    }

    fn run(&self, args: BrowserFetchArgs, ctx: &ToolContext) -> ToolResult {
        let Some(runtime) = &self.runtime else {
            return Err(ToolError::unavailable(
                "browser_fetch is unavailable in this agent context (no browser runtime attached)",
            ));
        };
        // Enforce active ExecutionPolicy (web_fetch_mode, allow/deny domains, CIDRs, private_network)
        // before dispatching to the browser runtime.
        let policy = ctx.execution_policy.snapshot();
        crate::web::validate_url_with_policy_sync(&args.url, &policy).map_err(ToolError::denied)?;

        let wait_ms = args.wait_ms.unwrap_or(1000).min(10_000) as u32;
        let max_chars = args
            .max_chars
            .map(|n| n as usize)
            .unwrap_or(crate::web::DEFAULT_WEB_MAX_CHARS);
        let text = runtime.fetch(
            BrowserFetchRequest {
                url: &args.url,
                account_id: args.account_id.as_deref(),
                wait_ms,
                max_chars,
            },
            &ctx.cancel,
        )?;
        Ok(ToolResponse::text(text))
    }
}
