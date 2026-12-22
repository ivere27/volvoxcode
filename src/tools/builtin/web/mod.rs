//! Web & browser tools (`browser` pack): `web_fetch`, `browser_fetch`, `browser_control`.
//!
//! Runtime browser capabilities are injected cleanly via the [`BrowserRuntime`] trait
//! rather than raw function pointers stored on `ToolContext`.

pub mod browser_control;
pub mod browser_fetch;
pub mod web_fetch;

pub use browser_control::{acknowledge_browser_help, BrowserControlTool};
pub use browser_fetch::{BrowserFetchArgs, BrowserFetchTool};
pub use web_fetch::{WebFetchArgs, WebFetchFormat, WebFetchTool};

use serde_json::Value;

use crate::agent::cancel::CancelToken;
use crate::tools::{ToolError, ToolResponse};

#[derive(Debug, Clone)]
pub struct BrowserFetchRequest<'a> {
    pub url: &'a str,
    pub account_id: Option<&'a str>,
    pub wait_ms: u32,
    pub max_chars: usize,
}

/// Runtime port backing `browser_fetch` and `browser_control`.
pub trait BrowserRuntime: Send + Sync {
    fn fetch(
        &self,
        req: BrowserFetchRequest<'_>,
        cancel: &CancelToken,
    ) -> Result<String, ToolError> {
        let _ = (req, cancel);
        Err(ToolError::unavailable(
            "browser_fetch is unavailable in this agent context (no browser runtime attached)",
        ))
    }

    fn control(&self, args: &Value, cancel: &CancelToken) -> Result<ToolResponse, ToolError> {
        let _ = (args, cancel);
        Err(ToolError::unavailable(
            "browser_control is unavailable in this agent context (no browser runtime attached)",
        ))
    }

    /// True when this session has already received `browser_control` `{"action":"help"}`
    /// in an earlier turn of the same conversation so follow-up turns do not re-lock.
    fn help_acknowledged(&self) -> bool {
        false
    }
}
