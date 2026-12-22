//! Shell chrome & BottomDock pane painters (`TopBar`, `Hint`, `Composer`, `Completion`,
//! `Subagents`, `Footer`, `TabBar`) plus on-demand `Selection` snapshot builders.
use crate::tui::{
    canvas::{Canvas, StyleBits},
    debug_log::DebugLogger,
    hit_map::{HitAction, HitMap, HitOwner, WheelTarget, LAYER_BASE},
    layout::{PaneId, Rect, TabBarLayout},
    markdown::{self, Face, Span},
    reducer::{PendingToolApproval, SelectionTarget, State, SubagentView, WorkspaceAlertKind},
    transcript::clip,
    usage,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(in crate::tui) const SPINNER_FRAMES: [&str; 10] =
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) fn spans_width(parts: &[(String, Face)]) -> usize {
    parts
        .iter()
        .flat_map(|(text, _)| markdown::strip_controls(text, false))
        .map(|ch| ch.width().unwrap_or(0))
        .sum()
}

pub(in crate::tui) fn clip_path_left(text: &str, max_width: usize) -> String {
    let cleaned = markdown::clean(text);
    let sanitized: String = markdown::strip_controls(&cleaned, false).collect();
    if sanitized.width() <= max_width {
        return sanitized;
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }

    let avail = max_width - 1;
    let mut used = 0usize;
    let mut start_byte = sanitized.len();
    for (idx, ch) in sanitized.char_indices().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > avail {
            break;
        }
        used += w;
        start_byte = idx;
    }
    let suffix = &sanitized[start_byte..];
    if let Some(sep_pos) = suffix.find(['/', '\\']) {
        let from_sep = &suffix[sep_pos..];
        if from_sep.len() > 1 {
            return format!("…{from_sep}");
        }
    }
    format!("…{suffix}")
}

pub(super) fn clip_spans(parts: Vec<(String, Face)>, max_width: usize) -> Vec<(String, Face)> {
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    for (text, face) in parts {
        let mut kept = String::new();
        for ch in markdown::strip_controls(&text, false) {
            let w = ch.width().unwrap_or(0);
            if used + w > max_width {
                truncated = true;
                break;
            }
            used += w;
            kept.push(ch);
        }
        if !kept.is_empty() {
            out.push((kept, face));
        }
        if truncated || used >= max_width {
            break;
        }
    }
    if truncated {
        while let Some((last, face)) = out.last() {
            if *face == Face::MUTED && last.chars().all(|c| c == ' ' || c == '·') {
                out.pop();
            } else {
                break;
            }
        }
    }
    out
}

/// Safe column count for `row` so right-aligned badges never land on the
/// bottom-right autowrap-protected corner cell `(screen_w - 1, screen_h - 1)`.
#[inline]
pub(in crate::tui) fn safe_row_width(row: u16, width: u16, height: u16) -> usize {
    let w = usize::from(width);
    if row.saturating_add(1) >= height {
        w.saturating_sub(1)
    } else {
        w
    }
}

impl State {
    pub(super) fn spinner(&self) -> &'static str {
        SPINNER_FRAMES[(self.turn.started.elapsed().as_millis() / 120 % 10) as usize]
    }

    pub(super) fn spinner_tick(&self) -> u64 {
        (self.turn.started.elapsed().as_millis() / 120 % 10) as u64
    }

    #[cfg(test)]
    pub(in crate::tui) fn status_text(&self, width: usize) -> String {
        self.status_spans(width)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    fn peer_workspace_alert_spans(&self) -> Vec<(String, Face)> {
        if self.daemon.peer_alerts.is_empty() {
            return Vec::new();
        }
        let own_raw = self
            .session
            .options
            .workspace
            .to_string_lossy()
            .into_owned();
        let own_canon = crate::domain::canonicalize_clean(&self.session.options.workspace)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());

        let mut peers: Vec<(&str, WorkspaceAlertKind)> = Vec::new();
        for alert in &self.daemon.peer_alerts {
            let ws = alert.workspace.as_str();
            if ws.is_empty() || ws == own_raw || own_canon.as_deref() == Some(ws) {
                continue;
            }
            peers.push((ws, alert.kind));
        }
        if peers.is_empty() {
            return Vec::new();
        }

        let basename = |ws: &str| -> String {
            std::path::Path::new(ws)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ws.to_owned())
        };
        let mut name_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for &(ws, _) in &peers {
            *name_counts.entry(basename(ws)).or_insert(0) += 1;
        }
        let nickname = |ws: &str| -> String {
            let base = basename(ws);
            if name_counts.get(&base).copied().unwrap_or(0) > 1 {
                if let Some(parent) = std::path::Path::new(ws)
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                {
                    return clip(&format!("{parent}/{base}"), 14);
                }
            }
            clip(&base, 12)
        };

        let shown = peers.len().min(2);
        let mut out = Vec::new();
        for (idx, &(ws, kind)) in peers.iter().take(shown).enumerate() {
            if idx > 0 {
                out.push((" ".into(), Face::MUTED));
            }
            let (icon, face) = match kind {
                WorkspaceAlertKind::Approval => ("?", Face::ACCENT_BOLD),
                WorkspaceAlertKind::Attention | WorkspaceAlertKind::Failed => {
                    ("!", Face::DANGER_BOLD)
                }
                WorkspaceAlertKind::Completed => ("*", Face::HIGHLIGHT_BOLD),
            };
            out.push((format!("{icon}{}", nickname(ws)), face));
        }
        if peers.len() > shown {
            out.push((format!(" +{}", peers.len() - shown), Face::MUTED));
        }
        out
    }

    pub(in crate::tui) fn status_spans(&self, width: usize) -> Vec<(String, Face)> {
        if width == 0 {
            return Vec::new();
        }
        let full_path = Self::format_workspace_home(&self.session.options.workspace);
        let quota = self
            .daemon
            .web_usage
            .as_ref()
            .filter(|usage| {
                let account_matches = usage.account_id == self.session.options.account;
                let provider = self
                    .daemon
                    .status
                    .as_ref()
                    .and_then(|s| s.provider_connection.as_ref())
                    .map(|c| c.server_id.as_str())
                    .filter(|id| !id.is_empty());
                let same_server = provider.is_none_or(|id| usage.server_id == id);
                account_matches && same_server
            })
            .map(|value| {
                let mut text = usage::footer(value);
                if self.daemon.web_usage_stale {
                    text.push_str(" (stale)");
                }
                let qface =
                    if self.daemon.web_usage_stale || text.contains("≈0%") || text.contains(":0%")
                    {
                        Face::DANGER_BOLD
                    } else {
                        Face::HIGHLIGHT
                    };
                (text, qface)
            })
            .or_else(|| {
                self.daemon
                    .api_usage
                    .as_ref()
                    .filter(|quota| quota.account_id == self.session.options.account)
                    .and_then(|quota| {
                        let mut text = usage::api_footer(quota)?;
                        if self.daemon.api_usage_stale {
                            text.push_str(" (stale)");
                        }
                        let qface = if self.daemon.api_usage_stale {
                            Face::DANGER_BOLD
                        } else {
                            Face::HIGHLIGHT
                        };
                        Some((text, qface))
                    })
            });

        let mut parts: Vec<(String, Face)> = Vec::new();
        let push_sep = |parts: &mut Vec<(String, Face)>| {
            if !parts.is_empty() {
                parts.push((" · ".into(), Face::MUTED));
            }
        };
        if let Some((mut q, qface)) = quota {
            if self.active_usage_seq.is_some() && !self.active_usage_full {
                q.push('…');
            }
            parts.push((q, qface));
        } else if self.active_usage_seq.is_some() && !self.active_usage_full {
            parts.push(("Usage:…".into(), Face::ACCENT));
        }

        if let Some(cleanup) = self
            .daemon
            .status
            .as_ref()
            .and_then(|s| s.chat_cleanup.as_ref())
        {
            let active = cleanup.pending + cleanup.running;
            let failed = cleanup.failed;
            if active > 0 {
                push_sep(&mut parts);
                parts.push((format!("Cleanup:{active}"), Face::ACCENT_BOLD));
            }
            if failed > 0 {
                push_sep(&mut parts);
                parts.push((format!("Cleanup:!{failed}"), Face::DANGER_BOLD));
            }
        }
        if let Some(history) = self.daemon.web_history_status.as_ref() {
            match history.state.as_str() {
                "pending" | "running" => {
                    push_sep(&mut parts);
                    parts.push((
                        format!("History:{} deleted", history.deleted),
                        Face::ACCENT_BOLD,
                    ));
                }
                "failed" | "interrupted" => {
                    push_sep(&mut parts);
                    parts.push(("History:!".into(), Face::DANGER_BOLD));
                }
                _ => {}
            }
        }

        let daemon = self.daemon_label();
        let daemon_face = if self.daemon.status_disconnected {
            Face::DANGER_BOLD
        } else {
            match daemon {
                "remote" | "local" => Face::MUTED,
                "checking" => Face::ACCENT,
                _ => Face::DANGER_BOLD,
            }
        };
        let daemon_text = match (daemon, self.daemon_remote_addr()) {
            ("remote" | "remote/offline", Some(addr)) => format!("{daemon}({addr})"),
            _ => daemon.to_owned(),
        };
        let priority_w = spans_width(&parts);

        push_sep(&mut parts);
        parts.push((
            clip(self.model_label(), if width < 100 { 12 } else { 24 }),
            Face::ACCENT,
        ));
        parts.push((" · ".into(), Face::MUTED));
        parts.push((clip(self.thinking_label(), 8), Face::MUTED));
        parts.push((" · ".into(), Face::MUTED));
        if !self.session.options.agent {
            parts.push(("CHAT".into(), Face::ACCENT));
        } else if self.session.options.yolo {
            parts.push(("YOLO".into(), Face::HIGHLIGHT_BOLD));
        } else {
            use crate::agent::sandbox::{ApprovalMode, ReadBoundary, SandboxMode};
            let policy = self.session.options.effective_policy();
            let (badge, face) = if policy.is_yolo() {
                ("YOLO", Face::HIGHLIGHT_BOLD)
            } else if policy.sandbox.mode == SandboxMode::Unrestricted {
                ("AGENT(unsandboxed)", Face::DANGER_BOLD)
            } else if policy.sandbox.mode == SandboxMode::ReadOnly {
                ("AGENT(ro)", Face::HIGHLIGHT_BOLD)
            } else if policy.approval.mode == ApprovalMode::Ask
                && policy.is_pack_auto_approved(crate::core::model::PACK_FS_EDIT)
                && policy.is_tool_auto_approved("run_shell")
            {
                ("AGENT(auto)", Face::HIGHLIGHT_BOLD)
            } else if policy.approval.mode == ApprovalMode::NeverAsk {
                ("AGENT(ci)", Face::HIGHLIGHT_BOLD)
            } else if policy.sandbox.filesystem.read_boundary == ReadBoundary::WorkspaceOnly
                && !policy.sandbox.allow_escalation
            {
                ("AGENT(strict)", Face::HIGHLIGHT_BOLD)
            } else {
                ("AGENT", Face::HIGHLIGHT_BOLD)
            };
            parts.push((badge.into(), face));
        }
        if self.session.options.temporary {
            parts.push((" · ".into(), Face::MUTED));
            parts.push(("TEMP".into(), Face::CODE_BOLD));
        }
        if self.debug.level > 0 {
            parts.push((" · ".into(), Face::MUTED));
            parts.push((
                format!(
                    "DBG:{}({})",
                    self.debug.level,
                    DebugLogger::label(self.debug.level)
                ),
                Face::ACCENT_BOLD,
            ));
        }
        parts.push((" · ".into(), Face::MUTED));
        let path_part_idx = parts.len();
        parts.push((String::new(), Face::TEXT));
        parts.push((" · ".into(), Face::MUTED));
        let status_usage = self.daemon.status.as_ref().and_then(|s| s.usage.as_ref());
        let token_str = if self.turn.in_tokens > 0 || self.turn.out_tokens > 0 {
            format!("T:{}/{}t", self.turn.in_tokens, self.turn.out_tokens)
        } else if let (Some(in_t), Some(out_t)) = (
            status_usage.and_then(|u| u.input_tokens),
            status_usage.and_then(|u| u.output_tokens),
        ) {
            format!("T:{in_t}/{out_t}t")
        } else {
            "T:?".to_owned()
        };
        parts.push((
            format!(
                "U:{}/{}c {token_str}",
                self.turn.in_chars, self.turn.out_chars
            ),
            Face::MUTED,
        ));
        let queued = status_usage.map(|u| u.queued).unwrap_or(0);
        parts.push((" · ".into(), Face::MUTED));
        parts.push((
            format!("Q:{queued}"),
            if queued > 0 {
                Face::ACCENT_BOLD
            } else {
                Face::MUTED
            },
        ));
        let secs = if self.busy() {
            self.turn.started.elapsed().as_secs()
        } else {
            0
        };
        parts.push((" · ".into(), Face::MUTED));
        parts.push((
            format!("{secs}s"),
            if self.busy() {
                Face::ACCENT
            } else {
                Face::MUTED
            },
        ));
        let (acct_label, acct_face) = if !self.has_provider() {
            ("no provider".into(), Face::DANGER_BOLD)
        } else {
            let acct_state = self
                .account()
                .map(|a| a.state.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("connecting");
            let acct_face = match acct_state {
                "ready" => Face::HIGHLIGHT,
                "awaiting_human" | "auth_required" => Face::DANGER_BOLD,
                _ => Face::MUTED,
            };
            let pid = self.provider_id();
            let same_provider_count = self.accounts().iter().filter(|a| a.provider == pid).count();
            let custom_alias = self
                .account()
                .and_then(|a| a.label.as_deref())
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains('@'));
            let acct_tag = if let Some(alias) = custom_alias {
                Some(clip(alias, 16))
            } else if same_provider_count > 1 {
                let id = self
                    .account()
                    .map(|a| a.id.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(self.session.options.account.as_str());
                Some(clip(id, 16))
            } else {
                None
            };
            let acct_label = match acct_tag {
                Some(tag) => format!("{pid}({tag}):{acct_state}"),
                None => format!("{pid}:{acct_state}"),
            };
            (acct_label, acct_face)
        };
        parts.push((" · ".into(), Face::MUTED));
        parts.push((acct_label, acct_face));

        let peer_alerts = self.peer_workspace_alert_spans();
        let right_text = clip(&daemon_text, width);
        let mut right_parts: Vec<(String, Face)> = Vec::new();
        let unread_alerts = self.alerts.unread_badge_count();
        if unread_alerts > 0 {
            let badge = format!("!{unread_alerts}");
            let badge_face = self
                .alerts
                .highest_unread_level()
                .map_or(Face::DANGER_BOLD, |level| level.badge_face());
            if width >= right_text.width() + badge.width() + 2 {
                right_parts.push((badge, badge_face));
                right_parts.push(("  ".into(), Face::MUTED));
            }
        }
        if !peer_alerts.is_empty() {
            let used_right = spans_width(&right_parts) + right_text.width();
            let alert_budget = width.saturating_sub(used_right + 2);
            if alert_budget >= 3 {
                let clipped_alerts = clip_spans(peer_alerts, alert_budget);
                if !clipped_alerts.is_empty() {
                    right_parts.extend(clipped_alerts);
                    right_parts.push(("  ".into(), Face::MUTED));
                }
            }
        }
        right_parts.push((right_text, daemon_face));
        let right_w = spans_width(&right_parts);
        let reserved_right = right_w + 2;
        let left_max = width.saturating_sub(reserved_right);
        let other_left_w = spans_width(&parts);
        let min_path_w = if width < 100 { 12 } else { 20 };
        let hint_reserve = if self.show_footer_shortcut_hint() {
            "? for shortcuts".len() + 2
        } else {
            0
        };
        let spare_for_path = if left_max >= other_left_w + hint_reserve + min_path_w {
            left_max - other_left_w - hint_reserve
        } else {
            left_max.saturating_sub(other_left_w)
        };
        let path_budget = spare_for_path.max(min_path_w);
        parts[path_part_idx].0 = clip_path_left(&full_path, path_budget);
        if priority_w > 0 && priority_w + reserved_right > width {
            let left_max = priority_w.min(width);
            let mut left = clip_spans(parts.clone(), left_max);
            let left_w = spans_width(&left);
            if left_w + 2 + right_w <= width {
                let pad = width - left_w - right_w;
                left.push((" ".repeat(pad), Face::MUTED));
                left.extend(right_parts);
                return left;
            }
            return clip_spans(parts, width);
        }
        if left_max == 0 {
            return right_parts;
        }
        let full_left_w = spans_width(&parts);
        let chosen_hint: Option<&'static str> = if self.show_footer_shortcut_hint() {
            const CANDIDATES: [&str; 3] = ["? for shortcuts", "? shortcuts", "? help"];
            if full_left_w <= left_max {
                let spare = width.saturating_sub(full_left_w + right_w);
                CANDIDATES
                    .into_iter()
                    .find(|label| spare >= label.len() + 4)
            } else {
                let min_left = priority_w.max(44);
                CANDIDATES.into_iter().find(|label| {
                    let reserve = label.len() + 4 + right_w;
                    width >= reserve && width - reserve >= min_left
                })
            }
        } else {
            None
        };
        let effective_left_max = match chosen_hint {
            Some(label) => width.saturating_sub(right_w + label.len() + 4),
            None => left_max,
        };
        let mut left = clip_spans(parts, effective_left_max);
        let left_w = spans_width(&left);
        if let Some(label) = chosen_hint {
            let pad_before_hint = width.saturating_sub(left_w + label.len() + 2 + right_w);
            if pad_before_hint > 0 {
                left.push((" ".repeat(pad_before_hint), Face::MUTED));
            }
            left.push((label.into(), Face::MUTED));
            left.push(("  ".into(), Face::MUTED));
            left.extend(right_parts);
        } else {
            let pad = width.saturating_sub(left_w + right_w);
            if pad > 0 {
                left.push((" ".repeat(pad), Face::MUTED));
            }
            left.extend(right_parts);
        }
        left
    }

    #[cfg(test)]
    pub(in crate::tui) fn subagent_rows(&self, height: usize) -> usize {
        usize::from(self.layout.subagent_rows(height, self.turn.subagents.len()))
    }

    pub(in crate::tui) fn subagent_line_spans(
        &self,
        index: usize,
        sub: &SubagentView,
        width: usize,
    ) -> Vec<(String, Face)> {
        let spinner = SPINNER_FRAMES[(sub.started.elapsed().as_millis() / 120 % 10) as usize];
        let label_limit = if width < 80 { 16 } else { 26 };
        let detail_limit = width.saturating_sub(54).max(12);
        let elapsed = format!("{:.1}s", sub.started.elapsed().as_secs_f64());
        let mut parts = vec![
            ("  ↳ ".into(), Face::MUTED),
            (format!("{spinner} #{} ", index + 1), Face::ACCENT_BOLD),
            (
                format!("[{}]", clip(&sub.label, label_limit)),
                Face::HIGHLIGHT_BOLD,
            ),
        ];
        if !sub.mode.is_empty() {
            parts.push((" ".into(), Face::MUTED));
            parts.push((sub.mode.clone(), Face::ACCENT));
        }
        if sub.max_steps > 0 && sub.current_step > 0 {
            parts.push((" · ".into(), Face::MUTED));
            parts.push((
                format!("{}/{}", sub.current_step, sub.max_steps),
                Face::MUTED,
            ));
        }
        if sub.tool_count > 0 {
            parts.push((" · ".into(), Face::MUTED));
            parts.push((
                format!(
                    "{} {}",
                    sub.tool_count,
                    if sub.tool_count == 1 { "tool" } else { "tools" }
                ),
                Face::MUTED,
            ));
        }
        let activity_text = if !sub.current_tool.is_empty() {
            sub.current_tool.as_str()
        } else if !sub.detail.is_empty() {
            sub.detail.as_str()
        } else {
            sub.phase.as_str()
        };
        if !activity_text.is_empty() {
            parts.push((" · ".into(), Face::MUTED));
            parts.push((clip(activity_text, detail_limit), Face::TEXT));
        }
        parts.push((" · ".into(), Face::MUTED));
        parts.push((elapsed, Face::MUTED));
        parts
    }

    #[cfg(test)]
    pub(in crate::tui) fn subagent_status_lines(&self, width: usize) -> Vec<String> {
        self.turn
            .subagents
            .iter()
            .enumerate()
            .map(|(i, sub)| {
                self.subagent_line_spans(i, sub, width)
                    .into_iter()
                    .map(|(text, _)| text)
                    .collect()
            })
            .collect()
    }

    pub(super) fn paint_top_bar(&self, canvas: &mut Canvas<'_>, rect: Rect, hit_map: &mut HitMap) {
        hit_map.begin_owner(HitOwner::Pane(PaneId::TopBar), LAYER_BASE);
        hit_map.end_owner();
        if rect.is_empty() {
            return;
        }
        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let w = usize::from(rect.w);
        let ws_name = self
            .session
            .options
            .workspace
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let tools_label = if self.session.options.no_shell {
            "file tools"
        } else {
            "file + shell tools"
        };
        let title_parts = [
            (" volvoxcode", Face::ACCENT_BOLD),
            (" · ", Face::MUTED),
            (ws_name.as_str(), Face::MUTED),
            (" · ", Face::MUTED),
            (
                tools_label,
                if self.session.options.no_shell {
                    Face::MUTED
                } else {
                    Face::TEXT
                },
            ),
        ];
        if let Some(first) = markdown::spans(&title_parts, w).first() {
            canvas.draw_line(0, 0, first, &self.theme, false);
        }
    }

    fn approval_hint_parts(
        &self,
        approval: &PendingToolApproval,
        include_esc: bool,
    ) -> Vec<(String, Face)> {
        let mut parts = vec![
            (" ".into(), Face::MUTED),
            ("[Y] Approve".into(), Face::HIGHLIGHT_BOLD),
            ("  ".into(), Face::MUTED),
            ("[N] Reject".into(), Face::DANGER_BOLD),
        ];
        if let Some(hint) = approval.always_allow.as_ref() {
            let label = crate::tui::state::turn::format_always_allow_action(hint);
            parts.push(("  ".into(), Face::MUTED));
            parts.push((label, Face::ACCENT_BOLD));
        }
        let count_text = if approval.call_count <= 1 {
            " · 1 tool".to_owned()
        } else {
            format!(" · {} tools", approval.call_count)
        };
        let origin = approval
            .source
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let queued = if self.turn.tool_approvals.len() > 1 {
            format!(" (+{} queued)", self.turn.tool_approvals.len() - 1)
        } else {
            String::new()
        };
        parts.push((
            format!("{count_text}{origin} · step {}{queued}", approval.step),
            Face::ACCENT,
        ));
        if include_esc {
            parts.push((" · Esc: interrupt".into(), Face::MUTED));
        }
        parts
    }

    pub(super) fn build_hint_line(
        &self,
        rect: Rect,
        screen: Rect,
        has_transcript: bool,
    ) -> (markdown::Line, Option<(u16, u16)>) {
        let w = usize::from(rect.w);
        let safe_w = safe_row_width(rect.y, screen.w, screen.h).min(w);
        let resume_notice = self.turn.resume_notice.as_ref().filter(|_| {
            matches!(
                self.overlay.as_ref(),
                Some(crate::tui::ui::overlay::Overlay::Resume(r)) if r.confirm_delete.is_none()
            )
        });
        let right_badge = if let Some(selected) = self.frame.selection().and_then(|s| s.text()) {
            Some((
                format!("{} chars selected ", selected.chars().count()),
                Face::ACCENT,
            ))
        } else {
            self.frame.clipboard_notice.as_ref().map(|notice| {
                let face = if notice.starts_with("Could not") {
                    Face::DANGER
                } else {
                    Face::HIGHLIGHT
                };
                (format!("✓ {notice} "), face)
            })
        };

        if has_transcript
            && self.frame.effective_scroll > 0
            && !self.blocking_overlay()
            && !self.frame.has_selection()
            && resume_notice.is_none()
            && safe_w > 0
        {
            let badge = self.scroll_bottom_badge();
            let spinner = self.spinner();
            let full_btn = badge.label(spinner);
            let compact_btn = badge.compact_label(spinner);
            if self.allows_tool_approval() {
                if let Some(approval) = self.turn.tool_approvals.front() {
                    let raw_btn = if safe_w >= full_btn.width() + 26 {
                        full_btn.as_str()
                    } else {
                        compact_btn.as_str()
                    };
                    let btn_text = clip(raw_btn, safe_w);
                    let btn_w = btn_text.width();
                    let left_budget = safe_w.saturating_sub(btn_w + 2);
                    if !btn_text.is_empty() && left_budget >= 23 {
                        let left_parts =
                            clip_spans(self.approval_hint_parts(approval, false), left_budget);
                        let left_w = spans_width(&left_parts);
                        let gap = safe_w.saturating_sub(left_w + btn_w);
                        let mut line: markdown::Line = left_parts
                            .into_iter()
                            .map(|(text, face)| Span { text, face })
                            .collect();
                        if gap > 0 {
                            line.push(Span {
                                text: " ".repeat(gap),
                                face: Face::MUTED,
                            });
                        }
                        let btn_start = left_w + gap;
                        line.push(Span {
                            text: btn_text,
                            face: Face::ACCENT_BOLD,
                        });
                        return (line, Some((btn_start as u16, (btn_start + btn_w) as u16)));
                    }
                    let line: markdown::Line =
                        clip_spans(self.approval_hint_parts(approval, false), safe_w)
                            .into_iter()
                            .map(|(text, face)| Span { text, face })
                            .collect();
                    return (line, None);
                }
            }
            let raw_btn = if safe_w >= 22 {
                full_btn.as_str()
            } else {
                compact_btn.as_str()
            };
            let btn_text = clip(raw_btn, safe_w);
            let btn_w = btn_text.width();
            if !btn_text.is_empty() {
                if let Some((right_text, badge_face)) = right_badge.as_ref() {
                    let badge_clipped = clip(right_text, safe_w);
                    let badge_w = badge_clipped.width();
                    if btn_w + 2 + badge_w <= safe_w {
                        let center_start = safe_w.saturating_sub(btn_w) / 2;
                        let start = if center_start + btn_w + 2 + badge_w <= safe_w {
                            center_start
                        } else {
                            safe_w.saturating_sub(badge_w + 2 + btn_w)
                        };
                        let gap = safe_w.saturating_sub(start + btn_w + badge_w);
                        let mut line = Vec::new();
                        if start > 0 {
                            line.push(Span {
                                text: " ".repeat(start),
                                face: Face::MUTED,
                            });
                        }
                        line.push(Span {
                            text: btn_text,
                            face: Face::ACCENT_BOLD,
                        });
                        if gap > 0 {
                            line.push(Span {
                                text: " ".repeat(gap),
                                face: Face::MUTED,
                            });
                        }
                        if !badge_clipped.is_empty() {
                            line.push(Span {
                                text: badge_clipped,
                                face: *badge_face,
                            });
                        }
                        return (line, Some((start as u16, (start + btn_w) as u16)));
                    }
                } else {
                    let start = safe_w.saturating_sub(btn_w) / 2;
                    let mut line = Vec::new();
                    if start > 0 {
                        line.push(Span {
                            text: " ".repeat(start),
                            face: Face::MUTED,
                        });
                    }
                    line.push(Span {
                        text: btn_text,
                        face: Face::ACCENT_BOLD,
                    });
                    return (line, Some((start as u16, (start + btn_w) as u16)));
                }
            }
        }

        if self.allows_tool_approval() && !self.frame.has_selection() && resume_notice.is_none() {
            if let Some(approval) = self.turn.tool_approvals.front() {
                let parts = self.approval_hint_parts(approval, true);
                let mut line = Vec::new();
                if let Some((badge, badge_face)) = right_badge {
                    let badge_clipped = clip(&badge, safe_w);
                    let badge_w = badge_clipped.width();
                    let left_max = safe_w.saturating_sub(badge_w + 2);
                    let left_parts = if left_max >= 8 {
                        clip_spans(parts, left_max)
                    } else {
                        Vec::new()
                    };
                    let left_w = spans_width(&left_parts);
                    let pad = safe_w.saturating_sub(left_w + badge_w);
                    for (text, face) in left_parts {
                        line.push(Span { text, face });
                    }
                    if pad > 0 {
                        line.push(Span {
                            text: " ".repeat(pad),
                            face: Face::MUTED,
                        });
                    }
                    if !badge_clipped.is_empty() {
                        line.push(Span {
                            text: badge_clipped,
                            face: badge_face,
                        });
                    }
                } else {
                    for (text, face) in clip_spans(parts, safe_w) {
                        line.push(Span { text, face });
                    }
                }
                return (line, None);
            }
        }

        let mut hint_is_live = false;
        let hint: Option<String> = if let Some(overlay_hint) = self
            .overlay
            .as_ref()
            .and_then(crate::tui::ui::overlay::Overlay::hint_line)
        {
            Some(overlay_hint.into())
        } else if self.frame.has_selection() {
            Some(" Drag to select · Release to copy · Esc cancels".into())
        } else if let Some(notice) = resume_notice {
            Some(format!(" {notice}"))
        } else if self.composer.history_index < self.composer.history.len() {
            Some(format!(
                " History {}/{} · ↑↓ edit/history · Enter send",
                self.composer.history_index + 1,
                self.composer.history.len()
            ))
        } else if !self.composer.files.is_empty() {
            Some(format!(
                " {} file(s): {} · Enter to send",
                self.composer.files.len(),
                self.composer
                    .files
                    .iter()
                    .map(|f| f.file_name().unwrap_or_default().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        } else if let Some(cycle) = self.composer.completion_cycle.as_ref().filter(|c| {
            self.composer.editor.text == c.expected_text
                && self.composer.editor.cursor == c.expected_cursor
                && c.values.len() > 1
        }) {
            let total = cycle.values.len();
            let preview: Vec<&str> = (0..total.min(3))
                .map(|offset| cycle.values[(cycle.index + offset) % total].trim_end())
                .collect();
            Some(format!(
                " Tab ({}/{total}) → {}",
                cycle.index + 1,
                preview.join("  ")
            ))
        } else if let Some(c) = &self.composer.completion {
            Some(format!(
                " Tab → {}",
                c.values
                    .iter()
                    .take(3)
                    .map(|s| s.trim_end())
                    .collect::<Vec<_>>()
                    .join("  ")
            ))
        } else if self.busy() {
            hint_is_live = true;
            let spinner = self.spinner();
            let active_thought_hint = if self.turn.active.is_some() && self.turn.stream.is_empty() {
                self.tool_blocks.latest_active_thought_hint()
            } else {
                None
            };
            let live_text_owned: String;
            let live_text = if let Some(hint) = active_thought_hint {
                live_text_owned = hint;
                live_text_owned.as_str()
            } else if self.turn.active.is_some()
                && self.turn.stream.is_empty()
                && !self.turn.thinking_preview.is_empty()
            {
                self.turn
                    .thinking_preview
                    .split_once(" thinking ")
                    .map_or(self.turn.thinking_preview.as_str(), |(_, rest)| {
                        &self.turn.thinking_preview
                            [self.turn.thinking_preview.len() - rest.len() - "thinking ".len()..]
                    })
                    .trim()
            } else {
                live_text_owned = self.activity.hint_label().into_owned();
                live_text_owned.as_str()
            };
            let suffix = if self.turn.active.is_some() {
                " · Esc: interrupt"
            } else if self.turn.pending.is_none()
                && self.activity.is_loading()
                && (self.active_refresh.is_some() || self.active_usage_seq.is_some())
            {
                " · Esc: cancel"
            } else {
                ""
            };
            if !suffix.is_empty() && w > live_text.width() + suffix.width() + 5 {
                Some(format!(" {spinner} {live_text}{suffix}"))
            } else {
                Some(format!(" {spinner} {live_text}"))
            }
        } else {
            None
        };
        let Some(hint) = hint else {
            let mut line = Vec::new();
            if let Some((badge, badge_face)) = right_badge {
                let badge_clipped = clip(&badge, safe_w);
                let badge_w = badge_clipped.width();
                let rule_w = safe_w.saturating_sub(badge_w + 1);
                if rule_w > 0 {
                    line.push(Span {
                        text: "─".repeat(rule_w),
                        face: Face::SUBTLE,
                    });
                }
                let pad = safe_w.saturating_sub(rule_w + badge_w);
                if pad > 0 {
                    line.push(Span {
                        text: " ".repeat(pad),
                        face: Face::MUTED,
                    });
                }
                if !badge_clipped.is_empty() {
                    line.push(Span {
                        text: badge_clipped,
                        face: badge_face,
                    });
                }
            } else if safe_w > 0 {
                line.push(Span {
                    text: "─".repeat(safe_w),
                    face: Face::SUBTLE,
                });
            }
            return (line, None);
        };
        let hint_face = if hint_is_live {
            Face::ACCENT
        } else {
            Face::MUTED
        };
        let mut line = Vec::new();
        if let Some((badge, badge_face)) = right_badge {
            let badge_clipped = clip(&badge, safe_w);
            let badge_w = badge_clipped.width();
            let left_max = safe_w.saturating_sub(badge_w + 2);
            let left_clipped = if left_max >= 8 {
                clip(&hint, left_max)
            } else {
                String::new()
            };
            let left_w = left_clipped.width();
            let pad = safe_w.saturating_sub(left_w + badge_w);
            if !left_clipped.is_empty() {
                line.push(Span {
                    text: left_clipped,
                    face: hint_face,
                });
            }
            if pad > 0 {
                line.push(Span {
                    text: " ".repeat(pad),
                    face: Face::MUTED,
                });
            }
            if !badge_clipped.is_empty() {
                line.push(Span {
                    text: badge_clipped,
                    face: badge_face,
                });
            }
        } else {
            let hint_clipped = clip(&hint, safe_w);
            if !hint_clipped.is_empty() {
                line.push(Span {
                    text: hint_clipped,
                    face: hint_face,
                });
            }
        }
        (line, None)
    }

    pub(super) fn paint_hint(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        has_transcript: bool,
        hit_map: &mut HitMap,
    ) {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Hint), LAYER_BASE);
        if rect.is_empty() {
            hit_map.end_owner();
            return;
        }
        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let safe_w = safe_row_width(rect.y, screen.w, screen.h).min(usize::from(rect.w));
        let hint_selected = self.frame.is_selecting(SelectionTarget::Hint);
        let (line, scroll_btn) = if hint_selected {
            (
                self.frame
                    .selection()
                    .and_then(|s| s.lines.first())
                    .cloned()
                    .unwrap_or_default(),
                None,
            )
        } else {
            self.build_hint_line(rect, screen, has_transcript)
        };

        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Hint));
        if let Some((start, end)) = scroll_btn {
            if end > start {
                hit_map.push_click(
                    Rect::new(rect.x + start, rect.y, end - start, 1),
                    HitAction::ScrollToBottom,
                );
            }
        }
        if !hint_selected && !self.turn.tool_approvals.is_empty() && self.allows_tool_approval() {
            let mut col = 0u16;
            let mut has_approve = false;
            let mut has_always = false;
            let mut has_reject = false;
            for span in &line {
                let sw = span.text.width() as u16;
                if !has_approve && span.text.starts_with("[Y]") && sw > 0 {
                    hit_map.push_click(
                        Rect::new(rect.x + col, rect.y, sw, 1),
                        HitAction::ApprovalApprove,
                    );
                    has_approve = true;
                } else if !has_always && span.text.starts_with("[A]") && sw > 0 {
                    hit_map.push_click(
                        Rect::new(rect.x + col, rect.y, sw, 1),
                        HitAction::ApprovalAlways,
                    );
                    has_always = true;
                } else if !has_reject && span.text.starts_with("[N]") && sw > 0 {
                    hit_map.push_click(
                        Rect::new(rect.x + col, rect.y, sw, 1),
                        HitAction::ApprovalReject,
                    );
                    has_reject = true;
                }
                col = col.saturating_add(sw);
            }
        }
        hit_map.end_owner();

        canvas.draw_line(0, 0, &line, &self.theme, false);
        if hint_selected {
            if let Some((column, selected)) = self
                .frame
                .selection()
                .and_then(|selection| selection.fragment_spans(0))
            {
                if !selected.is_empty() && column < safe_w {
                    canvas.draw_line(column as u16, 0, &selected, &self.theme, true);
                }
            }
        }
    }

    /// Paint the Composer pane and return its absolute cursor position `(col, row)`.
    pub(super) fn paint_composer(
        &mut self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        styled_rows: &[markdown::Line],
        editor_cursor: (usize, usize),
        hit_map: &mut HitMap,
    ) -> Option<(u16, u16)> {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Composer), LAYER_BASE);
        if rect.is_empty() {
            self.frame.editor_from = 0;
            hit_map.end_owner();
            return None;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Composer));
        hit_map.end_owner();

        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let visible = usize::from(rect.h);
        let (cursor_row, cursor_col) = editor_cursor;
        let rows_clamped = styled_rows.len().max(visible);
        let editor_from = cursor_row
            .saturating_sub(visible.saturating_sub(1))
            .min(rows_clamped.saturating_sub(visible));
        self.frame.editor_from = editor_from;

        let composer_selected = self.frame.is_selecting(SelectionTarget::Composer);
        let selected_slice: Vec<markdown::Line> = if composer_selected {
            self.frame
                .selection()
                .map(|s| s.lines.iter().take(visible).cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let end = (editor_from + visible).min(styled_rows.len());
        let start = editor_from.min(end);
        let lines: &[markdown::Line] = if composer_selected {
            &selected_slice
        } else {
            &styled_rows[start..end]
        };

        let w = usize::from(rect.w);
        for (i, line) in lines.iter().enumerate() {
            let y = i as u16;
            canvas.draw_str(
                0,
                y,
                if i == 0 { "> " } else { "  " },
                self.theme.accent.into(),
                self.theme.background.into(),
                StyleBits::NONE,
            );
            canvas.draw_line(2, y, line, &self.theme, false);
            if composer_selected {
                if let Some((column, selected)) = self
                    .frame
                    .selection()
                    .and_then(|selection| selection.fragment_spans(i))
                {
                    if !selected.is_empty() && 2 + column < w {
                        canvas.draw_line((2 + column) as u16, y, &selected, &self.theme, true);
                    }
                }
            }
        }

        let cx = rect.x + (cursor_col + 2).min(w.saturating_sub(1)) as u16;
        let cy = rect.y
            + cursor_row
                .saturating_sub(editor_from)
                .min(visible.saturating_sub(1)) as u16;
        Some((cx, cy))
    }

    pub(super) fn paint_completion(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        hit_map: &mut HitMap,
    ) {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Completion), LAYER_BASE);
        if self.composer.mention.is_none() && self.composer.hash.popup.is_some() {
            hit_map.end_owner();
            self.draw_hash_panel(canvas, rect, screen, hit_map);
            return;
        }
        let Some(mention) = &self.composer.mention else {
            hit_map.end_owner();
            return;
        };
        if rect.is_empty() {
            hit_map.end_owner();
            return;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Completion));
        hit_map.push_wheel(rect, WheelTarget::Mention);

        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let total_rows = usize::from(rect.h);

        // Top horizontal divider separating composer from the mention panel.
        let divider_w = safe_row_width(rect.y, screen.w, screen.h).min(usize::from(rect.w));
        canvas.draw_hline(
            0,
            0,
            divider_w as u16,
            '─',
            self.theme.subtle.into(),
            self.theme.background.into(),
        );

        if total_rows == 1 {
            hit_map.end_owner();
            return;
        }

        let has_hint = total_rows >= 3;
        let body_end = total_rows - usize::from(has_hint);

        if mention.matches.is_empty() {
            let safe_w = safe_row_width(rect.y + 1, screen.w, screen.h).min(usize::from(rect.w));
            if mention.loading {
                let spinner =
                    SPINNER_FRAMES[(mention.started_at.elapsed().as_millis() / 120 % 10) as usize];
                let msg = if mention.query.is_empty() {
                    " Fetching matches...".to_owned()
                } else {
                    format!(" Fetching matches for \"{}\"...", mention.query)
                };
                let line = markdown::spans(
                    &[
                        (" ", Face::MUTED),
                        (spinner, Face::ACCENT),
                        (&msg, Face::MUTED),
                    ],
                    safe_w.max(1),
                )
                .into_iter()
                .next()
                .unwrap_or_default();
                canvas.draw_line(0, 1, &line, &self.theme, false);
            } else {
                let msg = if mention.query.is_empty() {
                    "   No workspace files found".to_owned()
                } else {
                    format!("   No matches for \"{}\"", mention.query)
                };
                canvas.draw_str(
                    0,
                    1,
                    &clip(&msg, safe_w),
                    self.theme.muted.into(),
                    self.theme.background.into(),
                    StyleBits::NONE,
                );
            }
            if has_hint {
                let hint_local = total_rows as u16 - 1;
                let hint_w = safe_row_width(rect.y + hint_local, screen.w, screen.h)
                    .min(usize::from(rect.w));
                canvas.draw_str(
                    0,
                    hint_local,
                    &clip(" esc Cancel", hint_w),
                    self.theme.muted.into(),
                    self.theme.background.into(),
                    StyleBits::NONE,
                );
            }
            hit_map.end_owner();
            return;
        }

        let avail = body_end - 1;
        let has_overflow = mention.has_overflow_row() && avail >= 2;
        let (visible, local_offset) = mention.visible_window(total_rows);

        let first_row_w = safe_row_width(rect.y + 1, screen.w, screen.h).min(usize::from(rect.w));
        let max_display_cap = (first_row_w * 42 / 100).max(16);
        let display_col_w = visible
            .iter()
            .map(|m| m.display.width())
            .max()
            .unwrap_or(16)
            .clamp(12, max_display_cap)
            .min(first_row_w.saturating_sub(10).max(8));

        for (i, matched) in visible.iter().enumerate() {
            let local_y = 1 + i as u16;
            let abs_y = rect.y + local_y;
            let safe_w = safe_row_width(abs_y, screen.w, screen.h).min(usize::from(rect.w));
            let item_idx = mention.scroll + local_offset + i;
            let selected = item_idx == mention.selected;
            hit_map.push_click(
                Rect::new(rect.x, abs_y, rect.w, 1),
                HitAction::MentionItem(item_idx),
            );

            let indicator = if selected { "›" } else { " " };
            let display_text = clip(&matched.display, display_col_w);
            let display_pad = " ".repeat(display_col_w.saturating_sub(display_text.width()));
            let kind_label = format!("{:<4}", matched.kind.label());

            let prefix_w = 3 + display_text.width() + display_pad.len() + 2 + kind_label.width();
            let detail_budget = safe_w.saturating_sub(prefix_w + 2);
            let base_detail = if matched.detail.is_empty()
                && matched.kind == crate::tui::mentions::MentionKind::Git
            {
                "Git commit"
            } else {
                matched.detail.as_str()
            };
            let detail_owned;
            let detail_src = if matched.recent {
                detail_owned = if base_detail.is_empty() {
                    "Recent".to_owned()
                } else {
                    format!("Recent · {base_detail}")
                };
                detail_owned.as_str()
            } else {
                base_detail
            };
            let detail_text = if detail_budget >= 8 {
                clip(detail_src, detail_budget)
            } else {
                String::new()
            };

            if selected {
                let mut full = format!(" {indicator} {display_text}{display_pad}  {kind_label}");
                if !detail_text.is_empty() {
                    full.push_str("  ");
                    full.push_str(&detail_text);
                }
                let full = clip(&full, safe_w);
                canvas.fill_rect(
                    Rect::new(0, local_y, safe_w as u16, 1),
                    ' ',
                    self.theme.selected_text.into(),
                    self.theme.selected_background.into(),
                    StyleBits::NONE,
                );
                canvas.draw_str(
                    0,
                    local_y,
                    &full,
                    self.theme.selected_text.into(),
                    self.theme.selected_background.into(),
                    StyleBits::NONE,
                );
            } else {
                let mut parts: Vec<(&str, Face)> = vec![
                    ("   ", Face::TEXT),
                    (&display_text, Face::TEXT),
                    (&display_pad, Face::TEXT),
                    ("  ", Face::MUTED),
                    (
                        &kind_label,
                        match matched.kind {
                            crate::tui::mentions::MentionKind::Dir => Face::ACCENT,
                            crate::tui::mentions::MentionKind::Git => Face::HIGHLIGHT,
                            crate::tui::mentions::MentionKind::Url => Face::ACCENT,
                            crate::tui::mentions::MentionKind::File => Face::MUTED,
                        },
                    ),
                ];
                if !detail_text.is_empty() {
                    parts.push(("  ", Face::MUTED));
                    parts.push((&detail_text, Face::MUTED));
                }
                let line = markdown::spans(&parts, safe_w.max(1))
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                canvas.draw_line(0, local_y, &line, &self.theme, false);
            }
        }

        if has_overflow {
            let local_y = 1 + visible.len() as u16;
            let safe_w =
                safe_row_width(rect.y + local_y, screen.w, screen.h).min(usize::from(rect.w));
            let above = mention.hidden_above() + local_offset;
            let shown_end = (mention.scroll + local_offset + visible.len()).min(mention.total);
            let below = mention.total.saturating_sub(shown_end);
            let overflow_text = match (above > 0, below > 0) {
                (true, true) => format!("   ↑ {above} more · ↓ {below} more"),
                (false, true) => format!("   ↓ {below} more"),
                (true, false) => format!("   ↑ {above} more"),
                (false, false) => String::new(),
            };
            canvas.draw_str(
                0,
                local_y,
                &clip(&overflow_text, safe_w),
                self.theme.muted.into(),
                self.theme.background.into(),
                StyleBits::NONE,
            );
        }

        if has_hint {
            let hint_local = total_rows as u16 - 1;
            let hint_w =
                safe_row_width(rect.y + hint_local, screen.w, screen.h).min(usize::from(rect.w));
            let hint = clip(
                " ↑/↓ Navigate · enter Select · tab Complete · esc Cancel",
                hint_w,
            );
            canvas.draw_str(
                0,
                hint_local,
                &hint,
                self.theme.muted.into(),
                self.theme.background.into(),
                StyleBits::NONE,
            );
        }
        hit_map.end_owner();
    }

    fn draw_hash_panel(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        hit_map: &mut HitMap,
    ) {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Completion), LAYER_BASE);
        let Some(query) = &self.composer.hash.popup else {
            hit_map.end_owner();
            return;
        };
        if rect.is_empty() {
            hit_map.end_owner();
            return;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Completion));
        hit_map.push_wheel(rect, WheelTarget::Mention);
        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let total_rows = usize::from(rect.h);

        let divider_w = safe_row_width(rect.y, screen.w, screen.h).min(usize::from(rect.w));
        canvas.draw_hline(
            0,
            0,
            divider_w as u16,
            '─',
            self.theme.subtle.into(),
            self.theme.background.into(),
        );
        if total_rows == 1 {
            hit_map.end_owner();
            return;
        }

        let has_hint = total_rows >= 3;
        let body_end = total_rows - usize::from(has_hint);
        let matches = self
            .composer
            .hash
            .catalog
            .as_ref()
            .map_or_else(Vec::new, |c| {
                crate::tui::skills::filter_catalog(c, &query.query, 20, &self.composer.hash.recent)
            });

        if matches.is_empty() {
            let safe_w = safe_row_width(rect.y + 1, screen.w, screen.h).min(usize::from(rect.w));
            let msg = if query.query.is_empty() {
                "   No snippets or skills found (Ctrl+N to create)".to_owned()
            } else {
                format!("   No matches for #{} (Ctrl+N to create)", query.query)
            };
            canvas.draw_str(
                0,
                1,
                &clip(&msg, safe_w),
                self.theme.muted.into(),
                self.theme.background.into(),
                StyleBits::NONE,
            );
        } else {
            let avail = body_end.saturating_sub(1).max(1);
            let selected = self.composer.hash.selected.min(matches.len() - 1);
            let scroll = selected.saturating_sub(avail.saturating_sub(1));
            let visible = &matches[scroll..(scroll + avail).min(matches.len())];
            let first_row_w =
                safe_row_width(rect.y + 1, screen.w, screen.h).min(usize::from(rect.w));
            let name_col_w = visible
                .iter()
                .map(|e| e.name.width())
                .max()
                .unwrap_or(12)
                .clamp(8, (first_row_w * 30 / 100).max(12));
            for (i, entry) in visible.iter().enumerate() {
                let local_y = 1 + i as u16;
                let abs_y = rect.y + local_y;
                let safe_w = safe_row_width(abs_y, screen.w, screen.h).min(usize::from(rect.w));
                let item_idx = scroll + i;
                let is_selected = item_idx == selected;
                hit_map.push_click(
                    Rect::new(rect.x, abs_y, rect.w, 1),
                    HitAction::HashItem(item_idx),
                );
                let indicator = if is_selected { "›" } else { " " };
                let name_text = clip(&entry.name, name_col_w);
                let name_pad = " ".repeat(name_col_w.saturating_sub(name_text.width()));
                let badge = format!("{:<7} {:<9}", entry.kind.label(), entry.source.label());
                let pending_del = self
                    .composer
                    .hash
                    .pending_delete
                    .as_ref()
                    .is_some_and(|(src, n)| *src == entry.source && n == &entry.name);
                let detail = if pending_del {
                    "[confirm Ctrl+D]".to_owned()
                } else {
                    entry.preview()
                };
                let prefix = format!(" {indicator} {name_text}{name_pad}  {badge}");
                let detail_avail = safe_w.saturating_sub(prefix.width() + 2);
                let detail_text = if detail.is_empty() || detail_avail == 0 {
                    String::new()
                } else {
                    crate::tui::transcript::clip_with_ellipsis(&detail, detail_avail)
                };
                if is_selected {
                    let full = if detail_text.is_empty() {
                        prefix
                    } else {
                        format!("{prefix}  {detail_text}")
                    };
                    canvas.fill_rect(
                        Rect::new(0, local_y, safe_w as u16, 1),
                        ' ',
                        self.theme.selected_text.into(),
                        self.theme.selected_background.into(),
                        StyleBits::NONE,
                    );
                    canvas.draw_str(
                        0,
                        local_y,
                        &clip(&full, safe_w),
                        self.theme.selected_text.into(),
                        self.theme.selected_background.into(),
                        StyleBits::NONE,
                    );
                } else {
                    let badge_face = match entry.kind {
                        crate::tui::skills::EntryKind::Skill => Face::ACCENT,
                        crate::tui::skills::EntryKind::Snippet => Face::HIGHLIGHT,
                    };
                    let mut parts: Vec<(&str, Face)> = vec![
                        ("   ", Face::TEXT),
                        (&name_text, Face::TEXT),
                        (&name_pad, Face::TEXT),
                        ("  ", Face::MUTED),
                        (&badge, badge_face),
                    ];
                    if !detail_text.is_empty() {
                        parts.push(("  ", Face::MUTED));
                        parts.push((&detail_text, Face::MUTED));
                    }
                    let line = markdown::spans(&parts, safe_w.max(1))
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                    canvas.draw_line(0, local_y, &line, &self.theme, false);
                }
            }
        }

        if has_hint {
            let hint_local = total_rows as u16 - 1;
            let hint_w =
                safe_row_width(rect.y + hint_local, screen.w, screen.h).min(usize::from(rect.w));
            let hint = if self.composer.hash.pending_delete.is_some() {
                " ctrl+d Confirm delete  esc Cancel"
            } else {
                " enter/tab Insert  ctrl+n New  ctrl+e Edit  ctrl+y Copy  ctrl+d Delete  esc Cancel"
            };
            canvas.draw_str(
                0,
                hint_local,
                &clip(hint, hint_w),
                self.theme.muted.into(),
                self.theme.background.into(),
                StyleBits::NONE,
            );
        }
        hit_map.end_owner();
    }

    pub(super) fn build_subagents_lines(&self, rect: Rect) -> Vec<markdown::Line> {
        let w = usize::from(rect.w);
        let count = usize::from(rect.h);
        self.turn
            .subagents
            .iter()
            .take(count)
            .enumerate()
            .map(|(idx, sub)| {
                let sub_parts = self.subagent_line_spans(idx, sub, w);
                let sub_refs: Vec<(&str, Face)> = sub_parts
                    .iter()
                    .map(|(text, face)| (text.as_str(), *face))
                    .collect();
                markdown::spans(&sub_refs, w.max(1))
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            })
            .collect()
    }

    pub(super) fn paint_subagents(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
    ) {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Subagents), LAYER_BASE);
        if rect.is_empty() {
            hit_map.end_owner();
            return;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Subagents));
        let count = usize::from(rect.h);
        for idx in 0..self.turn.subagents.len().min(count) {
            hit_map.push_click(
                Rect::new(rect.x, rect.y + idx as u16, rect.w, 1),
                HitAction::FocusSubagent(idx),
            );
        }
        hit_map.end_owner();

        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let w = usize::from(rect.w);
        let count = usize::from(rect.h);
        let subagents_selected = self.frame.is_selecting(SelectionTarget::Subagents);
        let lines: Vec<markdown::Line> = if subagents_selected {
            self.frame
                .selection()
                .map(|s| s.lines.iter().take(count).cloned().collect())
                .unwrap_or_default()
        } else {
            self.build_subagents_lines(rect)
        };
        for (idx, sub_line) in lines.iter().enumerate() {
            let y = idx as u16;
            canvas.draw_line(0, y, sub_line, &self.theme, false);
            if subagents_selected {
                if let Some((column, selected)) = self
                    .frame
                    .selection()
                    .and_then(|selection| selection.fragment_spans(idx))
                {
                    if !selected.is_empty() && column < w {
                        canvas.draw_line(column as u16, y, &selected, &self.theme, true);
                    }
                }
            }
        }
    }

    pub(super) fn build_footer_line(&self, rect: Rect, screen: Rect) -> markdown::Line {
        let safe_w = safe_row_width(rect.y, screen.w, screen.h).min(usize::from(rect.w));
        let status_parts = self.status_spans(safe_w);
        let status_refs: Vec<(&str, Face)> = status_parts
            .iter()
            .map(|(text, face)| (text.as_str(), *face))
            .collect();
        markdown::spans(&status_refs, safe_w.max(1))
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    pub(super) fn paint_footer(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        hit_map: &mut HitMap,
    ) {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Footer), LAYER_BASE);
        if rect.is_empty() {
            hit_map.end_owner();
            return;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Footer));

        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let safe_w = safe_row_width(rect.y, screen.w, screen.h).min(usize::from(rect.w));
        let footer_selected = self.frame.is_selecting(SelectionTarget::Footer);
        let status_line = if footer_selected {
            self.frame
                .selection()
                .and_then(|s| s.lines.first())
                .cloned()
                .unwrap_or_default()
        } else {
            self.build_footer_line(rect, screen)
        };
        let unread_alerts = self.alerts.unread_badge_count();
        if unread_alerts > 0 && !footer_selected {
            let badge = format!("!{unread_alerts}");
            let mut x_acc = 0usize;
            for span in &status_line {
                let sw = span.text.width();
                if span.text == badge && x_acc < safe_w {
                    let bw = sw.min(safe_w.saturating_sub(x_acc)) as u16;
                    if bw > 0 {
                        hit_map.push_click(
                            Rect::new(rect.x + x_acc as u16, rect.y, bw, 1),
                            HitAction::OpenAlerts,
                        );
                    }
                    break;
                }
                x_acc += sw;
            }
        }
        hit_map.end_owner();
        canvas.draw_line(0, 0, &status_line, &self.theme, false);
        if footer_selected {
            if let Some((column, selected)) = self
                .frame
                .selection()
                .and_then(|selection| selection.fragment_spans(0))
            {
                if !selected.is_empty() && column < safe_w {
                    canvas.draw_line(column as u16, 0, &selected, &self.theme, true);
                }
            }
        }
    }

    pub(super) fn paint_tab_bar(
        &self,
        canvas: &mut Canvas<'_>,
        tb: &TabBarLayout,
        hit_map: &mut HitMap,
    ) {
        hit_map.begin_owner(HitOwner::TabBar(tb.id), LAYER_BASE);
        if tb.rect.is_empty() {
            hit_map.end_owner();
            return;
        }
        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let mut x: u16 = 0;
        for (idx, &pane_id) in tb.tabs.iter().enumerate() {
            if x >= tb.rect.w {
                break;
            }
            if idx > 0 {
                let sep_w = canvas.draw_str(
                    x,
                    0,
                    "│",
                    self.theme.subtle.into(),
                    self.theme.background.into(),
                    StyleBits::NONE,
                );
                x = x.saturating_add(sep_w);
                if x >= tb.rect.w {
                    break;
                }
            }
            let active = idx == tb.active;
            let label = format!(" {} ", pane_id.tab_label());
            let (fg, bg, attrs) = if active {
                (
                    self.theme.selected_text.into(),
                    self.theme.selected_background.into(),
                    StyleBits::BOLD,
                )
            } else {
                (
                    self.theme.muted.into(),
                    self.theme.background.into(),
                    StyleBits::NONE,
                )
            };
            let start_x = x;
            let drawn = canvas.draw_str(x, 0, &label, fg, bg, attrs);
            if drawn > 0 {
                hit_map.push_click(
                    Rect::new(tb.rect.x + start_x, tb.rect.y, drawn, 1),
                    HitAction::SelectTab(tb.id, idx),
                );
            }
            x = x.saturating_add(drawn);
        }
        hit_map.end_owner();
    }

    /// On-demand selection snapshot builder for Shell Chrome / BottomDock bands.
    /// Called ONCE on mouse-down; never invoked during steady-state rendering.
    pub(in crate::tui) fn chrome_selection_snapshot(
        &self,
        pane: PaneId,
    ) -> Option<Vec<markdown::Line>> {
        let layout = self.frame.layout()?;
        let rect = layout.pane(pane)?;
        let screen = layout.screen;
        match pane {
            PaneId::Hint => {
                let has_transcript = layout.pane(PaneId::Transcript).is_some_and(|r| r.h > 0);
                let (line, _) = self.build_hint_line(rect, screen, has_transcript);
                Some(vec![line])
            }
            PaneId::Composer => {
                let (styled_rows, _) = self
                    .composer
                    .editor
                    .styled_layout(crate::tui::layout::editor_width(usize::from(screen.w)));
                let visible = usize::from(rect.h);
                let end = (self.frame.editor_from + visible).min(styled_rows.len());
                let start = self.frame.editor_from.min(end);
                Some(styled_rows[start..end].to_vec())
            }
            PaneId::Subagents => Some(self.build_subagents_lines(rect)),
            PaneId::Footer => Some(vec![self.build_footer_line(rect, screen)]),
            _ => None,
        }
    }
}
