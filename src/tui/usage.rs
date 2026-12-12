use super::alerts::AlertLevel;
use crate::rpc::pb;

fn format_usage_metrics(u: &pb::Usage) -> String {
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
    usage: &pb::AccountUsage,
    provider_name: &str,
    account_label: &str,
    turn_in_tokens: u64,
    turn_out_tokens: u64,
    turn_in_chars: usize,
    turn_out_chars: usize,
) -> String {
    let (provider_id, quota_lines, quota_note) = match usage.quota.as_ref() {
        Some(pb::account_usage::Quota::Api(api)) => (
            if api.provider_id.is_empty() {
                usage.provider_id.as_str()
            } else {
                api.provider_id.as_str()
            },
            api.lines.as_slice(),
            api.note.as_deref(),
        ),
        _ => (usage.provider_id.as_str(), &[][..], None),
    };
    let mut lines = vec![format!(
        "**Provider usage** · {provider_name} (`{provider_id}`) · account {account_label}",
    )];
    for line in quota_lines {
        lines.push(format!("**{}**: {}", line.label, line.value));
    }
    if let Some(note) = quota_note {
        lines.push(note.to_owned());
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
    if let Some(cur) = usage.by_provider.iter().find(|s| s.provider == provider_id) {
        let metrics = cur
            .usage
            .as_ref()
            .map(format_usage_metrics)
            .unwrap_or_else(|| "0 turn(s) · 0 / 0 chars".into());
        lines.push(format!("**{provider_id}**: {metrics}"));
    } else {
        lines.push(format!("**{provider_id}**: 0 turns recorded yet."));
    }
    let others: Vec<&pb::ScopedUsage> = usage
        .by_provider
        .iter()
        .filter(|s| s.provider != provider_id)
        .collect();
    if !others.is_empty() {
        lines.push("**All providers**:".into());
        for entry in others {
            let metrics = entry
                .usage
                .as_ref()
                .map(format_usage_metrics)
                .unwrap_or_else(|| "0 turn(s) · 0 / 0 chars".into());
            lines.push(format!("- `{}`: {metrics}", entry.provider));
        }
    }
    if let Some(total) = usage.total.as_ref() {
        if total.completed > 0 || total.input_tokens.is_some() {
            lines.push(format!(
                "**Total (runtime)**: {}",
                format_usage_metrics(total)
            ));
        }
    }
    lines.join("\n")
}

fn clean_str(raw: &str) -> Option<String> {
    let cleaned: String = super::markdown::strip_controls(raw, false)
        .take(512)
        .collect();
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

fn clean_opt(raw: Option<&str>) -> Option<String> {
    raw.and_then(clean_str)
}

fn used_percent(limit: &pb::WebUsageLimit) -> Option<f64> {
    limit
        .used_percent
        .filter(|used| used.is_finite() && (0.0..=100.0).contains(used))
}

fn percent(value: f64) -> String {
    let number = format!("{value:.1}");
    format!("{}%", number.trim_end_matches('0').trim_end_matches('.'))
}

fn remaining_percent(limit: &pb::WebUsageLimit) -> Option<String> {
    used_percent(limit).map(|used| format!("≈{}", percent(100.0 - used)))
}

fn remaining(limit: &pb::WebUsageLimit) -> Option<String> {
    clean_opt(limit.remaining.as_deref()).or_else(|| remaining_percent(limit))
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

fn strip_md_bold(raw: &str) -> String {
    raw.replace("**", "")
}

/// Compact status-bar view of an `ApiQuota` response (balance / credits / spend).
pub(super) fn api_footer(quota: &pb::ApiQuota) -> Option<String> {
    let first = quota.lines.first()?;
    let label = clean_str(&first.label)?;
    let raw_value = strip_md_bold(&first.value);
    let value = clean_str(&raw_value)?;
    // Take only the primary figure before any parenthetical breakdown.
    let compact_value = value
        .split(" (")
        .next()
        .unwrap_or(&value)
        .split(" · ")
        .next()
        .unwrap_or(&value)
        .trim();
    let short_label = match label.as_str() {
        "Balance" => "Bal",
        "Credits" => "Cred",
        "30d Spend" => "30d",
        other => other,
    };
    let short_label = super::clip(short_label, 8).trim_end().to_owned();
    let short_val = super::clip(compact_value, 22).trim_end().to_owned();
    if short_val.is_empty() {
        None
    } else {
        Some(format!("{short_label}:{short_val}"))
    }
}

/// A compact view of the same observation printed by /usage. Keep unfamiliar
/// labels instead of guessing their quota windows from their position.
pub(super) fn footer(usage: &pb::WebUsage) -> String {
    if usage.limits.is_empty() {
        return "Left:unavailable".into();
    }
    usage
        .limits
        .iter()
        .take(2)
        .map(|limit| {
            let label = clean_str(&limit.label).unwrap_or_else(|| "Left".into());
            let short = match label.as_str() {
                "Current usage" => "Left".into(),
                "Weekly limit" => "Wk".into(),
                _ => super::clip(&label, 8).trim_end().to_owned(),
            };
            let balance = remaining_percent(limit)
                .or_else(|| remaining(limit))
                .unwrap_or_else(|| "?".into());
            let reset = clean_opt(limit.reset.as_deref())
                .map(|reset| format!(" @{}", super::clip(&compact_reset(&reset), 24).trim_end()))
                .unwrap_or_default();
            format!("{short}:{}{reset}", super::clip(&balance, 12))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
pub(super) fn report(usage: &pb::WebUsage) -> String {
    report_with_label(usage, None)
}

pub(super) fn report_with_label(usage: &pb::WebUsage, account_label: Option<&str>) -> String {
    let acct = account_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| clean_str(&usage.account_id))
        .unwrap_or_default();
    let mut lines = vec![format!(
        "**Web account usage** · {acct}{}",
        clean_opt(usage.plan.as_deref())
            .map(|plan| format!(" · **{plan}**"))
            .unwrap_or_default()
    )];
    for limit in &usage.limits {
        let balance = remaining(limit)
            .map(|r| format!("**{r} remaining**"))
            .unwrap_or_else(|| "Remaining: not reported".into());
        let reported = clean_opt(limit.used.as_deref());
        let used = match (used_percent(limit), reported) {
            (Some(used), Some(text)) if !text.contains(['%', '٪']) => {
                Some(format!("{} used ({text})", percent(used)))
            }
            (Some(used), None) => Some(format!("{} used", percent(used))),
            (_, text) => text,
        }
        .map(|u| format!(" · {u}"))
        .unwrap_or_default();
        let reset = clean_opt(limit.reset.as_deref())
            .map(|reset| format!(" · **{reset}**"))
            .unwrap_or_default();
        lines.push(format!(
            "**{}**: {balance}{used}{reset}",
            clean_str(&limit.label).unwrap_or_else(|| "Usage limit".into())
        ));
        if let Some(total) = clean_opt(limit.limit.as_deref()) {
            lines.push(format!("  Limit: {total}"));
        }
        if limit.status == "exhausted" {
            lines.push("  **Limit reached**".into());
        }
        if let Some(detail) = clean_str(&limit.detail) {
            lines.push(format!("  {detail}"));
        }
    }
    if usage.limits.is_empty() {
        lines.push("Usage limits are not reported by this account's web page.".into());
    }
    if let Some(updated) = clean_str(&usage.updated_label) {
        lines.push(updated);
    }
    if let Some(timezone) = clean_str(&usage.timezone) {
        lines.push(format!("Reset times: {timezone} (Chrome host)"));
    }
    lines.push("≈ remaining is calculated from the website's displayed percentage.".into());
    if let Some(notice) = clean_str(&usage.notice) {
        lines.push(notice);
    }
    lines.join("\n")
}

/// Classifies a `WebUsage` snapshot into `(AlertLevel, toast_summary, full_detail)`
/// for non-intrusive default `/usage` notifications.
pub(super) fn web_alert(
    usage: &pb::WebUsage,
    account_label: Option<&str>,
) -> (AlertLevel, String, String) {
    let exhausted = usage
        .limits
        .iter()
        .any(|l| l.status == "exhausted" || used_percent(l).is_some_and(|p| p >= 100.0));
    let near_limit = usage.limits.is_empty()
        || usage
            .limits
            .iter()
            .any(|l| used_percent(l).is_some_and(|p| p >= 90.0));
    let level = if exhausted {
        AlertLevel::Critical
    } else if near_limit {
        AlertLevel::Warning
    } else {
        AlertLevel::Info
    };
    let summary = if usage.limits.is_empty() {
        "Usage limits unavailable on web page".to_owned()
    } else {
        let compact = footer(usage);
        if exhausted {
            format!("Limit reached · {compact}")
        } else if let Some(plan) = clean_opt(usage.plan.as_deref()) {
            format!("{plan} · {compact}")
        } else {
            compact
        }
    };
    let detail = strip_md_bold(&report_with_label(usage, account_label));
    (level, summary, detail)
}

/// Classifies an API `AccountUsage` snapshot into `(AlertLevel, toast_summary, full_detail)`
/// for non-intrusive default `/usage` notifications.
#[allow(clippy::too_many_arguments)]
pub(super) fn api_alert(
    usage: &pb::AccountUsage,
    provider_id: &str,
    provider_name: &str,
    account_label: &str,
    turn_in_tokens: u64,
    turn_out_tokens: u64,
    turn_in_chars: usize,
    turn_out_chars: usize,
) -> (AlertLevel, String, String) {
    let api_quota = match usage.quota.as_ref() {
        Some(pb::account_usage::Quota::Api(api)) => Some(api),
        _ => None,
    };
    let footer_text = api_quota.and_then(api_footer);
    let note_text = api_quota
        .and_then(|api| api.note.as_deref())
        .and_then(clean_str);
    let level = if footer_text.is_none() {
        if let Some(note) = note_text.as_deref() {
            let lower = note.to_ascii_lowercase();
            if lower.contains("failed")
                || lower.contains("unavailable")
                || lower.contains("not configured")
                || lower.contains("requires")
                || lower.contains("permission")
                || lower.contains("unauthorized")
                || lower.contains("forbidden")
                || lower.contains("denied")
                || lower.contains("admin")
            {
                AlertLevel::Warning
            } else {
                AlertLevel::Info
            }
        } else {
            AlertLevel::Info
        }
    } else {
        AlertLevel::Info
    };
    let summary = if let Some(compact) = footer_text {
        format!("{provider_name} · {compact}")
    } else if let Some(note) = note_text {
        note
    } else {
        let metrics = usage
            .by_provider
            .iter()
            .find(|s| s.provider == provider_id)
            .and_then(|s| s.usage.as_ref())
            .map(format_usage_metrics)
            .unwrap_or_else(|| "0 turns recorded".into());
        format!("{provider_name} · {metrics}")
    };
    let detail = strip_md_bold(&api_report(
        usage,
        provider_name,
        account_label,
        turn_in_tokens,
        turn_out_tokens,
        turn_in_chars,
        turn_out_chars,
    ));
    (level, summary, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percentages_keep_zero_and_distinguish_unknown_counts_and_reset_timezone() {
        let result = report(&pb::WebUsage {
            account_id: "default".into(),
            plan: Some("PRO".into()),
            timezone: "Asia/Seoul".into(),
            limits: vec![
                pb::WebUsageLimit {
                    label: "Current usage".into(),
                    used: Some("1% used".into()),
                    used_percent: Some(1.0),
                    reset: Some("Resets at 5:41 AM".into()),
                    ..Default::default()
                },
                pb::WebUsageLimit {
                    label: "Weekly limit".into(),
                    used: Some("0% used".into()),
                    used_percent: Some(0.0),
                    ..Default::default()
                },
                pb::WebUsageLimit {
                    label: "Other".into(),
                    used: Some("<1% used".into()),
                    ..Default::default()
                },
                pb::WebUsageLimit {
                    label: "Full".into(),
                    used: Some("100% used".into()),
                    used_percent: Some(100.0),
                    status: "exhausted".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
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
        let value = pb::WebUsage {
            limits: vec![
                pb::WebUsageLimit {
                    label: "Current usage".into(),
                    used_percent: Some(25.0),
                    ..Default::default()
                },
                pb::WebUsageLimit {
                    label: "Weekly limit".into(),
                    used_percent: Some(0.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(footer(&value), "Left:≈75% Wk:≈100%");
        assert_eq!(
            footer(&pb::WebUsage {
                limits: vec![pb::WebUsageLimit {
                    label: "Images".into(),
                    remaining: Some("12 images".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            "Images:12 images"
        );
        assert_eq!(
            footer(&pb::WebUsage {
                limits: vec![pb::WebUsageLimit {
                    label: "Current usage".into(),
                    used: Some("<1% used".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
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

        let usage = pb::AccountUsage {
            provider_id: "deepseek".into(),
            account_id: "deepseek".into(),
            quota: Some(pb::account_usage::Quota::Api(pb::ApiQuota {
                provider_id: "deepseek".into(),
                account_id: "deepseek".into(),
                lines: ds_lines
                    .into_iter()
                    .map(|l| pb::QuotaLine {
                        label: l.label,
                        value: l.value,
                    })
                    .collect(),
                ..Default::default()
            })),
            by_provider: vec![
                pb::ScopedUsage {
                    provider: "deepseek".into(),
                    account_id: None,
                    usage: Some(pb::Usage {
                        completed: 3,
                        input_tokens: Some(1200),
                        output_tokens: Some(450),
                        cached_tokens: Some(600),
                        reasoning_tokens: Some(100),
                        ..Default::default()
                    }),
                },
                pb::ScopedUsage {
                    provider: "strata".into(),
                    account_id: None,
                    usage: Some(pb::Usage {
                        completed: 2,
                        input_tokens: Some(800),
                        output_tokens: Some(200),
                        ..Default::default()
                    }),
                },
            ],
            total: Some(pb::Usage {
                completed: 5,
                input_tokens: Some(2000),
                output_tokens: Some(650),
                ..Default::default()
            }),
            ..Default::default()
        };
        let rendered = api_report(&usage, "DeepSeek", "deepseek", 100, 50, 400, 200);
        assert!(rendered.contains("4.82 USD"));
        assert!(rendered.contains("1200 in / 450 out tokens (600 cached, 100 reasoning)"));
        assert!(rendered.contains("`strata`"));
        assert!(rendered.contains("2000 in / 650 out tokens"));
    }

    #[test]
    fn reset_dates_stay_next_to_percentages_in_report_and_footer() {
        let value = pb::WebUsage {
            limits: vec![
                pb::WebUsageLimit {
                    label: "Current usage".into(),
                    used_percent: Some(25.0),
                    reset: Some("Resets at 5:41 AM".into()),
                    ..Default::default()
                },
                pb::WebUsageLimit {
                    label: "Weekly limit".into(),
                    used_percent: Some(0.0),
                    reset: Some("Resets Nov 20 at 3:41 PM".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(footer(&value), "Left:≈75% @5:41am Wk:≈100% @Nov 20 3:41pm");
        let rep = report(&value);
        assert!(rep
            .lines()
            .any(|line| line.contains("25% used") && line.contains("Resets at 5:41 AM")));
        assert!(rep
            .lines()
            .any(|line| line.contains("0% used") && line.contains("Resets Nov 20 at 3:41 PM")));
        assert_eq!(
            footer(&pb::WebUsage {
                limits: vec![pb::WebUsageLimit {
                    label: "Weekly limit".into(),
                    used: Some("<1% used".into()),
                    reset: Some("2026-11-20 15:41".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            "Wk:? @2026-11-20 15:41"
        );
        assert_eq!(
            compact_reset("Réinitialisation le 20 novembre"),
            "Réinitialisation le 20 novembre"
        );
        let counted = pb::WebUsage {
            limits: vec![pb::WebUsageLimit {
                label: "Images".into(),
                used: Some("3 images".into()),
                remaining: Some("9 images".into()),
                used_percent: Some(25.0),
                reset: Some("2026-11-20".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(footer(&counted), "Images:≈75% @2026-11-20");
        assert!(report(&counted)
            .contains("9 images remaining** · 25% used (3 images) · **2026-11-20**"));

        let korean_resets = pb::WebUsage {
            limits: vec![
                pb::WebUsageLimit {
                    label: "Current usage".into(),
                    used: Some("0% 사용됨".into()),
                    used_percent: Some(0.0),
                    reset: Some("오후 1:39에 초기화".into()),
                    ..Default::default()
                },
                pb::WebUsageLimit {
                    label: "Weekly limit".into(),
                    used: Some("35% 사용됨".into()),
                    used_percent: Some(35.0),
                    reset: Some("11월 28일 오후 10:39에 초기화".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            footer(&korean_resets),
            "Left:≈100% @오후 1:39에 초기화 Wk:≈65% @11월 28일 오후 10:39에"
        );
        let korean_report = report(&korean_resets);
        assert!(korean_report.contains("**Current usage**: **≈100% remaining**"));
        assert!(korean_report.contains("**오후 1:39에 초기화**"));
        assert!(korean_report.contains("**Weekly limit**: **≈65% remaining**"));
        assert!(korean_report.contains("**11월 28일 오후 10:39에 초기화**"));
    }
}
