use crate::domain::{QuotaLine, ScopedUsageSummary, UsageSummary};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ApiUsageReport {
    pub provider_id: String,
    pub account_id: String,
    pub by_provider: Vec<ScopedUsageSummary>,
    pub total: UsageSummary,
    pub quota_lines: Vec<QuotaLine>,
    pub quota_note: Option<String>,
}

fn format_usage_metrics(u: &UsageSummary) -> String {
    let mut parts = vec![format!("{} turn(s)", u.completed)];
    match (u.input_tokens, u.output_tokens) {
        (Some(in_t), Some(out_t)) if in_t > 0 || out_t > 0 => {
            let mut tok = format!("{in_t} in / {out_t} out tokens");
            let mut extra = Vec::new();
            if let Some(c) = u.cached_tokens.filter(|&v| v > 0) {
                extra.push(format!("{c} cached"));
            }
            if let Some(r) = u.reasoning_tokens.filter(|&v| v > 0) {
                extra.push(format!("{r} reasoning"));
            }
            if !extra.is_empty() {
                tok.push_str(&format!(" ({})", extra.join(", ")));
            }
            parts.push(tok);
        }
        _ => {
            parts.push(format!("{} / {} chars", u.input_chars, u.output_chars));
        }
    }
    parts.join(" · ")
}

pub(super) fn api_report(
    report: &ApiUsageReport,
    provider_name: &str,
    account_label: &str,
    turn_in_tokens: u64,
    turn_out_tokens: u64,
    turn_in_chars: usize,
    turn_out_chars: usize,
) -> String {
    let mut lines = vec![format!(
        "**Provider usage** · {provider_name} (`{}`) · account {account_label}",
        report.provider_id
    )];
    for line in &report.quota_lines {
        lines.push(format!("**{}**: {}", line.label, line.value));
    }
    if let Some(note) = &report.quota_note {
        lines.push(note.clone());
    }
    if turn_in_tokens > 0 || turn_out_tokens > 0 || turn_in_chars > 0 || turn_out_chars > 0 {
        if turn_in_tokens > 0 || turn_out_tokens > 0 {
            lines.push(format!(
                "**This turn**: {turn_in_tokens} in / {turn_out_tokens} out tokens ({turn_in_chars} / {turn_out_chars} chars)"
            ));
        } else {
            lines.push(format!(
                "**This turn**: {turn_in_chars} / {turn_out_chars} chars"
            ));
        }
    }
    if let Some(cur) = report
        .by_provider
        .iter()
        .find(|s| s.provider == report.provider_id)
    {
        lines.push(format!(
            "**{}**: {}",
            report.provider_id,
            format_usage_metrics(&cur.usage)
        ));
    } else {
        lines.push(format!("**{}**: 0 turns recorded yet.", report.provider_id));
    }
    let others: Vec<&ScopedUsageSummary> = report
        .by_provider
        .iter()
        .filter(|s| s.provider != report.provider_id)
        .collect();
    if !others.is_empty() {
        lines.push("**All providers**:".into());
        for entry in others {
            lines.push(format!(
                "- `{}`: {}",
                entry.provider,
                format_usage_metrics(&entry.usage)
            ));
        }
    }
    if report.total.completed > 0 || report.total.input_tokens.is_some() {
        lines.push(format!(
            "**Total (runtime)**: {}",
            format_usage_metrics(&report.total)
        ));
    }
    lines.join("\n")
}

fn field(value: &Value, name: &str) -> Option<String> {
    value[name]
        .as_str()
        .map(|s| {
            super::markdown::strip_controls(s, false)
                .take(512)
                .collect::<String>()
        })
        .filter(|s| !s.trim().is_empty())
}

fn used_percent(limit: &Value) -> Option<f64> {
    limit["used_percent"]
        .as_f64()
        .filter(|used| used.is_finite() && (0.0..=100.0).contains(used))
}

fn percent(value: f64) -> String {
    let number = format!("{value:.1}");
    format!("{}%", number.trim_end_matches('0').trim_end_matches('.'))
}

fn remaining_percent(limit: &Value) -> Option<String> {
    used_percent(limit).map(|used| format!("≈{}", percent(100.0 - used)))
}

fn remaining(limit: &Value) -> Option<String> {
    field(limit, "remaining").or_else(|| remaining_percent(limit))
}

fn compact_reset(reset: &str) -> String {
    // Shorten the English display labels without inferring a missing date.
    // Other languages and unfamiliar formats retain the provider's wording.
    let reset = reset.strip_prefix("Resets ").unwrap_or(reset);
    reset
        .strip_prefix("at ")
        .unwrap_or(reset)
        .replace(" at ", " ")
        .replace(" AM", "am")
        .replace(" PM", "pm")
}

/// A compact view of the same observation printed by /usage. Keep unfamiliar
/// labels instead of guessing their quota windows from their position.
pub(super) fn footer(value: &Value) -> String {
    let limits = value["limits"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if limits.is_empty() {
        return "Left:unavailable".into();
    }
    limits
        .iter()
        .take(2)
        .map(|limit| {
            let label = field(limit, "label").unwrap_or_else(|| "Left".into());
            let short = match label.as_str() {
                "Current usage" => "Left".into(),
                "Weekly limit" => "Wk".into(),
                _ => super::clip(&label, 8).trim_end().to_owned(),
            };
            let balance = remaining_percent(limit)
                .or_else(|| remaining(limit))
                .unwrap_or_else(|| "?".into());
            let reset = field(limit, "reset")
                .map(|reset| format!(" @{}", super::clip(&compact_reset(&reset), 24).trim_end()))
                .unwrap_or_default();
            format!("{short}:{}{reset}", super::clip(&balance, 12))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[allow(dead_code)]
pub(super) fn report(value: &Value) -> String {
    report_with_label(value, None)
}

pub(super) fn report_with_label(value: &Value, account_label: Option<&str>) -> String {
    let acct = account_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| field(value, "account_id"))
        .unwrap_or_default();
    let mut lines = vec![format!(
        "**Web account usage** · {acct}{}",
        field(value, "plan")
            .map(|plan| format!(" · **{plan}**"))
            .unwrap_or_default()
    )];
    if let Some(limits) = value["limits"].as_array() {
        for limit in limits {
            let balance = remaining(limit)
                .map(|r| format!("**{r} remaining**"))
                .unwrap_or_else(|| "Remaining: not reported".into());
            let reported = field(limit, "used");
            let used = match (used_percent(limit), reported) {
                (Some(used), Some(text)) if !text.contains(['%', '٪']) => {
                    Some(format!("{} used ({text})", percent(used)))
                }
                (Some(used), None) => Some(format!("{} used", percent(used))),
                (_, text) => text,
            }
            .map(|u| format!(" · {u}"))
            .unwrap_or_default();
            let reset = field(limit, "reset")
                .map(|reset| format!(" · **{reset}**"))
                .unwrap_or_default();
            lines.push(format!(
                "**{}**: {balance}{used}{reset}",
                field(limit, "label").unwrap_or_else(|| "Usage limit".into())
            ));
            if let Some(total) = field(limit, "limit") {
                lines.push(format!("  Limit: {total}"));
            }
            if limit["status"] == "exhausted" {
                lines.push("  **Limit reached**".into());
            }
            if let Some(detail) = field(limit, "detail") {
                lines.push(format!("  {detail}"));
            }
        }
        if limits.is_empty() {
            lines.push("Usage limits are not reported by this account's web page.".into());
        }
    }
    if let Some(updated) = field(value, "updated_label") {
        lines.push(updated);
    }
    if let Some(timezone) = field(value, "timezone") {
        lines.push(format!("Reset times: {timezone} (Chrome host)"));
    }
    lines.push("≈ remaining is calculated from the website's displayed percentage.".into());
    if let Some(notice) = field(value, "notice") {
        lines.push(notice);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percentages_keep_zero_and_distinguish_unknown_counts_and_reset_timezone() {
        let result = report(
            &json!({"account_id":"default","plan":"PRO","timezone":"Asia/Seoul","limits":[
                {"label":"Current usage","used":"1% used","used_percent":1.0,"reset":"Resets at 5:41 AM"},
                {"label":"Weekly limit","used":"0% used","used_percent":0.0},
                {"label":"Other","used":"<1% used"},
                {"label":"Full","used":"100% used","used_percent":100.0,"status":"exhausted"}
            ]}),
        );
        assert!(result.contains("**≈99% remaining** · 1% used"));
        assert!(result.contains("**≈100% remaining** · 0% used"));
        assert!(result.contains("Remaining: not reported · <1% used"));
        assert!(result.contains("**≈0% remaining**"));
        assert!(result.contains("**Limit reached**"));
        assert!(result.contains("Resets at 5:41 AM"));
        assert!(result.contains("Asia/Seoul (Chrome host)"));
    }

    #[test]
    fn footer_uses_reported_remaining_and_does_not_invent_unknown_quota_windows() {
        let value = json!({"limits":[
            {"label":"Current usage","used_percent":25.0},
            {"label":"Weekly limit","used_percent":0.0}
        ]});
        assert_eq!(footer(&value), "Left:≈75% Wk:≈100%");
        assert_eq!(
            footer(&json!({"limits":[{"label":"Images","remaining":"12 images"}]})),
            "Images:12 images"
        );
        assert_eq!(
            footer(&json!({"limits":[{"label":"Current usage","used":"<1% used"}]})),
            "Left:?"
        );
    }

    #[test]
    fn api_usage_report_includes_provider_quotas_and_breakdown() {
        let ds_lines = crate::provider::api::quota::parse_deepseek_balances(&json!({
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

        let report = ApiUsageReport {
            provider_id: "deepseek".into(),
            account_id: "deepseek".into(),
            by_provider: vec![
                ScopedUsageSummary {
                    provider: "deepseek".into(),
                    account_id: None,
                    usage: UsageSummary {
                        completed: 3,
                        input_tokens: Some(1200),
                        output_tokens: Some(450),
                        cached_tokens: Some(600),
                        reasoning_tokens: Some(100),
                        ..Default::default()
                    },
                },
                ScopedUsageSummary {
                    provider: "strata".into(),
                    account_id: None,
                    usage: UsageSummary {
                        completed: 2,
                        input_tokens: Some(800),
                        output_tokens: Some(200),
                        ..Default::default()
                    },
                },
            ],
            total: UsageSummary {
                completed: 5,
                input_tokens: Some(2000),
                output_tokens: Some(650),
                ..Default::default()
            },
            quota_lines: ds_lines,
            quota_note: None,
        };
        let rendered = api_report(&report, "DeepSeek", "deepseek", 100, 50, 400, 200);
        assert!(rendered.contains("4.82 USD"));
        assert!(rendered.contains("1200 in / 450 out tokens (600 cached, 100 reasoning)"));
        assert!(rendered.contains("`strata`"));
        assert!(rendered.contains("2000 in / 650 out tokens"));
    }

    #[test]
    fn reset_dates_stay_next_to_percentages_in_report_and_footer() {
        let value = json!({"limits":[
            {"label":"Current usage","used_percent":25.0,"reset":"Resets at 5:41 AM"},
            {"label":"Weekly limit","used_percent":0.0,"reset":"Resets Nov 20 at 3:41 PM"}
        ]});
        assert_eq!(footer(&value), "Left:≈75% @5:41am Wk:≈100% @Nov 20 3:41pm");
        let report = report(&value);
        assert!(report
            .lines()
            .any(|line| line.contains("25% used") && line.contains("Resets at 5:41 AM")));
        assert!(report
            .lines()
            .any(|line| line.contains("0% used") && line.contains("Resets Nov 20 at 3:41 PM")));
        assert_eq!(
            footer(
                &json!({"limits":[{"label":"Weekly limit","used":"<1% used","reset":"2026-11-20 15:41"}]})
            ),
            "Wk:? @2026-11-20 15:41"
        );
        assert_eq!(
            compact_reset("Réinitialisation le 20 novembre"),
            "Réinitialisation le 20 novembre"
        );
        let counted = json!({"limits":[{"label":"Images","used":"3 images","remaining":"9 images","used_percent":25.0,"reset":"2026-11-20"}]});
        assert_eq!(footer(&counted), "Images:≈75% @2026-11-20");
        assert!(super::report(&counted)
            .contains("9 images remaining** · 25% used (3 images) · **2026-11-20**"));

        // Normalized English labels from data-testid paired with raw localized reset strings.
        let korean_resets = json!({"limits":[
            {"label":"Current usage","used":"0% 사용됨","used_percent":0.0,"reset":"오후 1:39에 초기화"},
            {"label":"Weekly limit","used":"35% 사용됨","used_percent":35.0,"reset":"11월 28일 오후 10:39에 초기화"}
        ]});
        assert_eq!(
            footer(&korean_resets),
            "Left:≈100% @오후 1:39에 초기화 Wk:≈65% @11월 28일 오후 10:39에"
        );
        let korean_report = super::report(&korean_resets);
        assert!(korean_report.contains("**Current usage**: **≈100% remaining**"));
        assert!(korean_report.contains("**오후 1:39에 초기화**"));
        assert!(korean_report.contains("**Weekly limit**: **≈65% remaining**"));
        assert!(korean_report.contains("**11월 28일 오후 10:39에 초기화**"));
    }
}
