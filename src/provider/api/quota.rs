//! Live billing / balance / quota lookup adapters for API-backed providers.
//!
//! Executed on the provider host using its `ProviderContext` (credentials store
//! and server environment), so both local and remote daemon modes resolve keys
//! from `<server_root>/credentials.json` identically.

use super::{http_client, resolve_api_key};
use crate::{
    agent::CancelToken,
    domain::{now_ms, Account, ApiQuotaReport, AuthMode, ErrorCode, QuotaLine},
    provider::ProviderContext,
};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProviderQuotaResult {
    lines: Vec<QuotaLine>,
    note: Option<String>,
}

struct QuotaFetchContext<'a> {
    provider_ctx: &'a ProviderContext<'a>,
    account: &'a Account,
    endpoint: &'a str,
    auth_mode: AuthMode,
    default_api_key_env: Option<&'a str>,
    cancel: CancelToken,
}

impl QuotaFetchContext<'_> {
    fn resolve_key(
        &self,
        adapter_default_env: Option<&str>,
    ) -> std::result::Result<String, String> {
        let env_fallback = self.default_api_key_env.or(adapter_default_env);
        match resolve_api_key(
            self.provider_ctx,
            self.account,
            AuthMode::ApiKey,
            env_fallback,
        ) {
            Ok(Some(key)) => Ok(key),
            Ok(None) => Err(
                "API key is not configured for this account; showing local token totals.".into(),
            ),
            Err(err) => Err(format!(
                "Live quota unavailable ({}); showing local token totals.",
                err.message
            )),
        }
    }
}

/// Extensible per-provider adapter for live balance / billing / quota lookup.
/// Add a new provider by implementing this trait and appending it to [`QUOTA_ADAPTERS`].
trait ProviderQuotaAdapter: Sync {
    fn matches(&self, provider_id: &str, endpoint: &str) -> bool;
    fn fetch(&self, ctx: &QuotaFetchContext<'_>) -> ProviderQuotaResult;
}

struct DeepSeekQuotaAdapter;
impl ProviderQuotaAdapter for DeepSeekQuotaAdapter {
    fn matches(&self, provider_id: &str, endpoint: &str) -> bool {
        provider_id == "deepseek" || endpoint.contains("api.deepseek.com")
    }

    fn fetch(&self, ctx: &QuotaFetchContext<'_>) -> ProviderQuotaResult {
        let key = match ctx.resolve_key(Some("DEEPSEEK_API_KEY")) {
            Ok(key) => key,
            Err(note) => {
                return ProviderQuotaResult {
                    lines: Vec::new(),
                    note: Some(note),
                };
            }
        };
        let url = if ctx.endpoint.is_empty() || ctx.endpoint.contains("api.deepseek.com") {
            "https://api.deepseek.com/user/balance".to_owned()
        } else {
            format!(
                "{}/user/balance",
                ctx.endpoint.trim_end_matches('/').trim_end_matches("/v1")
            )
        };
        let headers = vec![("Authorization".into(), format!("Bearer {key}"))];
        match http_client::get_json(&url, &headers, 5, 10, ctx.cancel.clone()) {
            Ok(body) => {
                let lines = parse_deepseek_balances(&body);
                let note = lines
                    .is_empty()
                    .then(|| "DeepSeek balance endpoint returned no balance entries.".into());
                ProviderQuotaResult { lines, note }
            }
            Err(err) => ProviderQuotaResult {
                lines: Vec::new(),
                note: Some(format!(
                    "DeepSeek balance lookup failed ({}); showing local token totals.",
                    err.message
                )),
            },
        }
    }
}

struct OpenRouterQuotaAdapter;
impl ProviderQuotaAdapter for OpenRouterQuotaAdapter {
    fn matches(&self, provider_id: &str, endpoint: &str) -> bool {
        provider_id == "openrouter" || endpoint.contains("openrouter.ai")
    }

    fn fetch(&self, ctx: &QuotaFetchContext<'_>) -> ProviderQuotaResult {
        let key = match ctx.resolve_key(Some("OPENROUTER_API_KEY")) {
            Ok(key) => key,
            Err(note) => {
                return ProviderQuotaResult {
                    lines: Vec::new(),
                    note: Some(note),
                };
            }
        };
        let base = if ctx.endpoint.is_empty() || ctx.endpoint.contains("openrouter.ai") {
            "https://openrouter.ai/api/v1".to_owned()
        } else {
            ctx.endpoint.trim_end_matches('/').to_owned()
        };
        let headers = vec![("Authorization".into(), format!("Bearer {key}"))];
        let credits_res = http_client::get_json(
            &format!("{base}/credits"),
            &headers,
            5,
            10,
            ctx.cancel.clone(),
        );
        let key_res =
            http_client::get_json(&format!("{base}/key"), &headers, 5, 10, ctx.cancel.clone());
        let credits = credits_res.as_ref().ok();
        let key_info = key_res.as_ref().ok();
        let lines = parse_openrouter_credits(credits, key_info);
        let note = if lines.is_empty() {
            credits_res.err().or_else(|| key_res.err()).map(|err| {
                format!(
                    "OpenRouter credits lookup failed ({}); showing local token totals.",
                    err.message
                )
            })
        } else {
            None
        };
        ProviderQuotaResult { lines, note }
    }
}

struct OpenAiQuotaAdapter;
impl ProviderQuotaAdapter for OpenAiQuotaAdapter {
    fn matches(&self, provider_id: &str, endpoint: &str) -> bool {
        provider_id == "openai" || endpoint.contains("api.openai.com")
    }

    fn fetch(&self, ctx: &QuotaFetchContext<'_>) -> ProviderQuotaResult {
        let key = match ctx.resolve_key(Some("OPENAI_API_KEY")) {
            Ok(key) => key,
            Err(note) => {
                return ProviderQuotaResult {
                    lines: Vec::new(),
                    note: Some(note),
                };
            }
        };
        let start_time = unix_now_secs().saturating_sub(30 * 86_400);
        let base = if ctx.endpoint.is_empty() || ctx.endpoint.contains("api.openai.com") {
            "https://api.openai.com/v1".to_owned()
        } else {
            ctx.endpoint.trim_end_matches('/').to_owned()
        };
        let url = format!("{base}/organization/costs?start_time={start_time}&limit=31");
        let headers = vec![("Authorization".into(), format!("Bearer {key}"))];
        match http_client::get_json(&url, &headers, 5, 10, ctx.cancel.clone()) {
            Ok(body) => ProviderQuotaResult {
                lines: parse_openai_costs(&body),
                note: None,
            },
            Err(err) if err.code == ErrorCode::AuthRequired => ProviderQuotaResult {
                lines: Vec::new(),
                note: Some(
                    "OpenAI billing API requires an Admin key (`sk-admin-...`); showing local token totals."
                        .into(),
                ),
            },
            Err(err) => ProviderQuotaResult {
                lines: Vec::new(),
                note: Some(format!(
                    "OpenAI billing lookup failed ({}); showing local token totals.",
                    err.message
                )),
            },
        }
    }
}

struct AnthropicQuotaAdapter;
impl ProviderQuotaAdapter for AnthropicQuotaAdapter {
    fn matches(&self, provider_id: &str, endpoint: &str) -> bool {
        provider_id == "claude" || endpoint.contains("api.anthropic.com")
    }

    fn fetch(&self, ctx: &QuotaFetchContext<'_>) -> ProviderQuotaResult {
        let key = match ctx.resolve_key(Some("ANTHROPIC_API_KEY")) {
            Ok(key) => key,
            Err(note) => {
                return ProviderQuotaResult {
                    lines: Vec::new(),
                    note: Some(note),
                };
            }
        };
        let starting_at = format_unix_iso8601_utc(unix_now_secs().saturating_sub(30 * 86_400));
        let base = if ctx.endpoint.is_empty() || ctx.endpoint.contains("api.anthropic.com") {
            "https://api.anthropic.com/v1".to_owned()
        } else {
            ctx.endpoint.trim_end_matches('/').to_owned()
        };
        let url =
            format!("{base}/organizations/cost_report?starting_at={starting_at}&bucket_width=1d");
        let headers = vec![
            ("x-api-key".into(), key),
            ("anthropic-version".into(), "2023-06-01".into()),
        ];
        match http_client::get_json(&url, &headers, 5, 10, ctx.cancel.clone()) {
            Ok(body) => ProviderQuotaResult {
                lines: parse_anthropic_costs(&body),
                note: None,
            },
            Err(err) if err.code == ErrorCode::AuthRequired => ProviderQuotaResult {
                lines: Vec::new(),
                note: Some(
                    "Anthropic cost API requires an Admin key (`sk-ant-admin-...`); showing local token totals."
                        .into(),
                ),
            },
            Err(err) => ProviderQuotaResult {
                lines: Vec::new(),
                note: Some(format!(
                    "Anthropic cost lookup failed ({}); showing local token totals.",
                    err.message
                )),
            },
        }
    }
}

struct GeminiQuotaAdapter;
impl ProviderQuotaAdapter for GeminiQuotaAdapter {
    fn matches(&self, provider_id: &str, endpoint: &str) -> bool {
        provider_id == "gemini" || endpoint.contains("generativelanguage.googleapis.com")
    }

    fn fetch(&self, _ctx: &QuotaFetchContext<'_>) -> ProviderQuotaResult {
        ProviderQuotaResult {
            lines: Vec::new(),
            note: Some(
                "Gemini API quota is managed in Google AI Studio / Cloud Billing; showing local token totals."
                    .into(),
            ),
        }
    }
}

static QUOTA_ADAPTERS: &[&dyn ProviderQuotaAdapter] = &[
    &DeepSeekQuotaAdapter,
    &OpenRouterQuotaAdapter,
    &OpenAiQuotaAdapter,
    &AnthropicQuotaAdapter,
    &GeminiQuotaAdapter,
];

pub fn fetch_quota(
    provider_id: &str,
    endpoint: &str,
    auth_mode: AuthMode,
    default_api_key_env: Option<&str>,
    ctx: &ProviderContext<'_>,
    account: &Account,
    cancel: CancelToken,
) -> ApiQuotaReport {
    let fetch_ctx = QuotaFetchContext {
        provider_ctx: ctx,
        account,
        endpoint,
        auth_mode,
        default_api_key_env,
        cancel,
    };
    let _ = fetch_ctx.auth_mode;
    let result = QUOTA_ADAPTERS
        .iter()
        .find(|adapter| adapter.matches(provider_id, endpoint))
        .map(|adapter| adapter.fetch(&fetch_ctx))
        .unwrap_or_default();
    ApiQuotaReport {
        provider_id: provider_id.to_owned(),
        account_id: account.id.clone(),
        server_id: String::new(),
        lines: result.lines,
        note: result.note,
        checked_at: now_ms(),
    }
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_unix_iso8601_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T00:00:00Z")
}

pub fn parse_deepseek_balances(value: &Value) -> Vec<QuotaLine> {
    value["balance_infos"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let currency = item["currency"].as_str()?.trim();
                    let total = item["total_balance"].as_str()?.trim();
                    if currency.is_empty() || total.is_empty() {
                        return None;
                    }
                    let granted = item["granted_balance"].as_str().unwrap_or("0").trim();
                    let topped = item["topped_up_balance"].as_str().unwrap_or("0").trim();
                    Some(QuotaLine {
                        label: "Balance".into(),
                        value: format!(
                            "**{total} {currency}** (topped up: {topped}, granted: {granted})"
                        ),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_openrouter_credits(
    credits: Option<&Value>,
    key_info: Option<&Value>,
) -> Vec<QuotaLine> {
    let mut out = Vec::new();
    if let Some(data) = credits.and_then(|v| v.get("data")) {
        if let (Some(total), Some(used)) =
            (data["total_credits"].as_f64(), data["total_usage"].as_f64())
        {
            let remaining = (total - used).max(0.0);
            out.push(QuotaLine {
                label: "Credits".into(),
                value: format!(
                    "**${remaining:.4} remaining** (${used:.4} used / ${total:.4} total)"
                ),
            });
        }
    }
    if let Some(data) = key_info.and_then(|v| v.get("data")) {
        let mut parts = Vec::new();
        if let Some(rem) = data["limit_remaining"].as_f64() {
            parts.push(format!("**${rem:.4} key limit remaining**"));
        } else if let Some(limit) = data["limit"].as_f64() {
            parts.push(format!("limit ${limit:.4}"));
        }
        if let Some(daily) = data["usage_daily"].as_f64() {
            parts.push(format!("today ${daily:.4}"));
        }
        if let Some(monthly) = data["usage_monthly"].as_f64() {
            parts.push(format!("month ${monthly:.4}"));
        }
        if parts.is_empty() {
            if let Some(usage) = data["usage"].as_f64() {
                parts.push(format!("total used ${usage:.4}"));
            }
        }
        if !parts.is_empty() {
            out.push(QuotaLine {
                label: "Key usage".into(),
                value: parts.join(" · "),
            });
        }
    }
    out
}

pub fn parse_openai_costs(value: &Value) -> Vec<QuotaLine> {
    let Some(buckets) = value["data"].as_array() else {
        return Vec::new();
    };
    let mut total_usd = 0.0f64;
    let mut currency = "USD".to_owned();
    let mut seen = false;
    for bucket in buckets {
        if let Some(results) = bucket["results"].as_array() {
            for res in results {
                let amount = res["amount"]["value"]
                    .as_f64()
                    .or_else(|| res["amount"]["value"].as_str()?.parse::<f64>().ok());
                if let Some(v) = amount {
                    total_usd += v;
                    seen = true;
                    if let Some(cur) = res["amount"]["currency"].as_str().filter(|s| !s.is_empty())
                    {
                        currency = cur.to_ascii_uppercase();
                    }
                }
            }
        }
    }
    if !seen {
        return vec![QuotaLine {
            label: "30d Spend".into(),
            value: "**$0.00 USD**".into(),
        }];
    }
    vec![QuotaLine {
        label: "30d Spend".into(),
        value: format!("**{total_usd:.4} {currency}**"),
    }]
}

pub fn parse_anthropic_costs(value: &Value) -> Vec<QuotaLine> {
    let Some(buckets) = value["data"].as_array() else {
        return Vec::new();
    };
    let mut total_usd = 0.0f64;
    let mut currency = "USD".to_owned();
    let mut seen = false;
    for bucket in buckets {
        if let Some(results) = bucket["results"].as_array() {
            for res in results {
                let amount = res["amount"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| res["amount"].as_f64());
                if let Some(v) = amount {
                    total_usd += v;
                    seen = true;
                    if let Some(cur) = res["currency"].as_str().filter(|s| !s.is_empty()) {
                        currency = cur.to_ascii_uppercase();
                    }
                }
            }
        }
    }
    if !seen {
        return vec![QuotaLine {
            label: "30d Spend".into(),
            value: "**$0.00 USD**".into(),
        }];
    }
    vec![QuotaLine {
        label: "30d Spend".into(),
        value: format!("**{total_usd:.4} {currency}**"),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_parsers_extract_expected_lines() {
        let ds_lines = parse_deepseek_balances(&json!({
            "is_available": true,
            "balance_infos": [{
                "currency": "USD",
                "total_balance": "4.82",
                "granted_balance": "0.00",
                "topped_up_balance": "4.82"
            }]
        }));
        assert_eq!(ds_lines.len(), 1);
        assert!(ds_lines[0].value.contains("4.82 USD"));

        let or_lines = parse_openrouter_credits(
            Some(&json!({"data": {"total_credits": 10.0, "total_usage": 0.85}})),
            Some(&json!({"data": {"limit_remaining": 9.15, "usage_daily": 0.25}})),
        );
        assert_eq!(or_lines.len(), 2);
        assert!(or_lines[0].value.contains("$9.1500 remaining"));
        assert!(or_lines[1].value.contains("today $0.2500"));

        let oai_lines = parse_openai_costs(&json!({
            "data": [
                {"results": [{"amount": {"value": 1.25, "currency": "usd"}}]},
                {"results": [{"amount": {"value": 0.75, "currency": "usd"}}]}
            ]
        }));
        assert_eq!(oai_lines.len(), 1);
        assert!(oai_lines[0].value.contains("2.0000 USD"));

        let ant_lines = parse_anthropic_costs(&json!({
            "data": [
                {"results": [{"amount": "3.50", "currency": "USD"}]}
            ]
        }));
        assert_eq!(ant_lines.len(), 1);
        assert!(ant_lines[0].value.contains("3.5000 USD"));
    }
}
