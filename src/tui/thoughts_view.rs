//! Interactive `/thoughts` browser and quantitative analytics overlay.
use super::{
    canvas::Canvas,
    hit_map::HitMap,
    layout::Rect,
    markdown::{self, Face, Span},
    theme::Theme,
    transcript::clip,
};
use crate::domain::*;
use crossterm::event::{self, KeyCode, KeyModifiers};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum ThoughtsAction {
    None,
    Close,
    List(ListThoughtsFilter),
    Get(String),
    Stats {
        workspace: Option<String>,
        days: Option<u32>,
    },
    ResumeConversation(String),
    Copy(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ThoughtsViewMode {
    Browser,
    Stats,
}

#[derive(Clone, Debug)]
pub(super) struct ThoughtsViewState {
    pub mode: ThoughtsViewMode,
    pub scope_label: String,
    pub filter: ListThoughtsFilter,
    pub items: Vec<ThoughtSummaryRecord>,
    pub total: u64,
    pub selected: usize,
    pub detail: Option<ThoughtDetailRecord>,
    pub detail_scroll: usize,
    pub show_raw_redacted: bool,
    pub search_input: Option<String>,
    pub stats: Option<ThoughtStatsRecord>,
    pub stats_scroll: usize,
    pub stats_selected_outlier: usize,
    pub narrow_show_detail: bool,
    pub retention_days: u32,
}

impl ThoughtsViewState {
    pub(super) fn new_browser(
        scope_label: String,
        filter: ListThoughtsFilter,
        retention_days: u32,
    ) -> Self {
        Self {
            mode: ThoughtsViewMode::Browser,
            scope_label,
            filter,
            items: Vec::new(),
            total: 0,
            selected: 0,
            detail: None,
            detail_scroll: 0,
            show_raw_redacted: false,
            search_input: None,
            stats: None,
            stats_scroll: 0,
            stats_selected_outlier: 0,
            narrow_show_detail: false,
            retention_days,
        }
    }

    pub(super) fn new_stats(
        scope_label: String,
        filter: ListThoughtsFilter,
        retention_days: u32,
    ) -> Self {
        let mut s = Self::new_browser(scope_label, filter, retention_days);
        s.mode = ThoughtsViewMode::Stats;
        s
    }

    pub(super) fn selected_summary(&self) -> Option<&ThoughtSummaryRecord> {
        self.items.get(self.selected)
    }

    pub(super) fn selected_plain_text(&self) -> Option<String> {
        let detail = self.detail.as_ref()?;
        let mut out = String::new();
        for b in &detail.blocks {
            if let ThoughtBlock::Plain { text, .. } = b {
                if !text.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub(in crate::tui) fn handle_key(&mut self, key: event::KeyEvent) -> ThoughtsAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let Some(buf) = self.search_input.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    self.search_input = None;
                }
                KeyCode::Enter => {
                    let q = buf.trim().to_owned();
                    self.search_input = None;
                    self.filter.query = (!q.is_empty()).then_some(q);
                    self.filter.offset = 0;
                    self.mode = ThoughtsViewMode::Browser;
                    return ThoughtsAction::List(self.filter.clone());
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    buf.push(c);
                }
                _ => {}
            }
            return ThoughtsAction::None;
        }
        match self.mode {
            ThoughtsViewMode::Browser => match key.code {
                KeyCode::Esc => {
                    if self.narrow_show_detail {
                        self.narrow_show_detail = false;
                    } else {
                        return ThoughtsAction::Close;
                    }
                }
                KeyCode::Char('q' | 'Q') if !ctrl && !alt => return ThoughtsAction::Close,
                KeyCode::Char('c' | 'C') if ctrl => return ThoughtsAction::Close,
                KeyCode::Up if !alt => {
                    if self.selected > 0 {
                        self.selected -= 1;
                        self.detail_scroll = 0;
                        if let Some(item) = self.selected_summary() {
                            return ThoughtsAction::Get(item.id.clone());
                        }
                    }
                }
                KeyCode::Down if !alt => {
                    if self.selected + 1 < self.items.len() {
                        self.selected += 1;
                        self.detail_scroll = 0;
                        if let Some(item) = self.selected_summary() {
                            return ThoughtsAction::Get(item.id.clone());
                        }
                    }
                }
                KeyCode::Up if alt => {
                    self.detail_scroll = self.detail_scroll.saturating_sub(3);
                }
                KeyCode::Down if alt => {
                    self.detail_scroll = self.detail_scroll.saturating_add(3);
                }
                KeyCode::PageUp => {
                    self.detail_scroll = self.detail_scroll.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    self.detail_scroll = self.detail_scroll.saturating_add(10);
                }
                KeyCode::Enter => {
                    self.narrow_show_detail = !self.narrow_show_detail;
                }
                KeyCode::Char('/') if !ctrl && !alt => {
                    self.search_input = Some(self.filter.query.clone().unwrap_or_default());
                }
                KeyCode::Char('r' | 'R') if !ctrl && !alt => {
                    self.show_raw_redacted = !self.show_raw_redacted;
                }
                KeyCode::Char('y' | 'Y') if !ctrl && !alt => {
                    if let Some(text) = self.selected_plain_text() {
                        return ThoughtsAction::Copy(text);
                    }
                }
                KeyCode::Char('g' | 'G') if !ctrl && !alt => {
                    if let Some(item) = self.selected_summary() {
                        let conv_id = item.conversation_id.clone();
                        if !conv_id.is_empty() {
                            return ThoughtsAction::ResumeConversation(conv_id);
                        }
                    }
                }
                KeyCode::Char('s' | 'S') if !ctrl && !alt => {
                    self.mode = ThoughtsViewMode::Stats;
                    return ThoughtsAction::Stats {
                        workspace: self.filter.workspace.clone(),
                        days: self.filter.days,
                    };
                }
                _ => {}
            },
            ThoughtsViewMode::Stats => match key.code {
                KeyCode::Esc | KeyCode::Char('q' | 'Q') if !ctrl && !alt => {
                    return ThoughtsAction::Close;
                }
                KeyCode::Char('c' | 'C') if ctrl => return ThoughtsAction::Close,
                KeyCode::Char('b' | 'B') if !ctrl && !alt => {
                    self.mode = ThoughtsViewMode::Browser;
                    if self.items.is_empty() {
                        return ThoughtsAction::List(self.filter.clone());
                    }
                }
                KeyCode::Up => {
                    self.stats_selected_outlier = self.stats_selected_outlier.saturating_sub(1);
                }
                KeyCode::Down => {
                    let max_idx = self
                        .stats
                        .as_ref()
                        .map(|s| s.top_outliers.len().saturating_sub(1))
                        .unwrap_or(0);
                    self.stats_selected_outlier = (self.stats_selected_outlier + 1).min(max_idx);
                }
                KeyCode::PageUp => {
                    self.stats_scroll = self.stats_scroll.saturating_sub(8);
                }
                KeyCode::PageDown => {
                    self.stats_scroll = self.stats_scroll.saturating_add(8);
                }
                KeyCode::Enter => {
                    if let Some(outlier) = self
                        .stats
                        .as_ref()
                        .and_then(|s| s.top_outliers.get(self.stats_selected_outlier))
                        .cloned()
                    {
                        let id = outlier.id.clone();
                        self.items = vec![outlier];
                        self.total = 1;
                        self.selected = 0;
                        self.detail = None;
                        self.detail_scroll = 0;
                        self.narrow_show_detail = true;
                        self.mode = ThoughtsViewMode::Browser;
                        return ThoughtsAction::Get(id);
                    }
                }
                _ => {}
            },
        }
        ThoughtsAction::None
    }

    pub(in crate::tui) fn handle_paste(&mut self, text: &str) {
        if let Some(buf) = self.search_input.as_mut() {
            buf.extend(text.chars().filter(|ch| !ch.is_control()));
        }
    }

    pub(in crate::tui) fn handle_wheel(&mut self, up: bool) {
        match self.mode {
            ThoughtsViewMode::Browser => {
                self.detail_scroll = if up {
                    self.detail_scroll.saturating_sub(3)
                } else {
                    self.detail_scroll.saturating_add(3)
                };
            }
            ThoughtsViewMode::Stats => {
                self.stats_scroll = if up {
                    self.stats_scroll.saturating_sub(3)
                } else {
                    self.stats_scroll.saturating_add(3)
                };
            }
        }
    }
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn retention_badge(days: u32) -> String {
    if days == 0 {
        "keep unlimited".into()
    } else {
        format!("keep {days}d")
    }
}

fn highlight_query_line(text: &str, query: Option<&str>, base_face: Face) -> markdown::Line {
    let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) else {
        return vec![Span {
            text: text.to_owned(),
            face: base_face,
        }];
    };
    let lower_text = text.to_lowercase();
    let lower_q = q.to_lowercase();
    if lower_q.is_empty() || !lower_text.contains(&lower_q) {
        return vec![Span {
            text: text.to_owned(),
            face: base_face,
        }];
    }
    // Use character-indexed matching when byte lengths match; fallback to plain if Unicode case changes byte length.
    if lower_text.len() != text.len() {
        return vec![Span {
            text: text.to_owned(),
            face: base_face,
        }];
    }
    let mut spans = Vec::new();
    let mut pos = 0usize;
    while pos < text.len() {
        if let Some(rel) = lower_text[pos..].find(&lower_q) {
            let start = pos + rel;
            let end = start + lower_q.len();
            if start > pos {
                spans.push(Span {
                    text: text[pos..start].to_owned(),
                    face: base_face,
                });
            }
            spans.push(Span {
                text: text[start..end].to_owned(),
                face: Face::SEARCH_MATCH,
            });
            pos = end;
        } else {
            spans.push(Span {
                text: text[pos..].to_owned(),
                face: base_face,
            });
            break;
        }
    }
    spans
}

fn render_detail_lines(
    detail: Option<&ThoughtDetailRecord>,
    summary_fallback: Option<&ThoughtSummaryRecord>,
    width: usize,
    query: Option<&str>,
    show_raw_redacted: bool,
) -> Vec<markdown::Line> {
    let w = width.max(1);
    let Some(summary) = detail.map(|d| &d.summary).or(summary_fallback) else {
        return markdown::literal("Select a thought step to inspect.", Face::MUTED, w);
    };
    let mut out = Vec::new();
    let model = if summary.model.is_empty() {
        "(model)"
    } else {
        summary.model.as_str()
    };
    let level = if summary.thinking_level.is_empty() {
        "auto"
    } else {
        summary.thinking_level.as_str()
    };
    let header_str = format!(
        "[step {}] {model} · {level}{}",
        summary.step,
        if summary.temp_chat { " · /temp" } else { "" }
    );
    out.extend(markdown::literal(&header_str, Face::ACCENT_BOLD, w));

    let tok_str = summary
        .reasoning_tokens
        .map(|t| format!(" · {t}t"))
        .unwrap_or_default();
    let timing_str = format!(
        "Timing: think {} · answer {} · tools {}{tok_str}",
        fmt_ms(summary.timing.thinking_ms),
        fmt_ms(summary.timing.answer_ms),
        fmt_ms(summary.timing.tools_ms),
    );
    out.extend(markdown::literal(&timing_str, Face::MUTED, w));

    if !summary.task_preview.is_empty() {
        out.extend(markdown::prefixed(
            "Task: ",
            Face::MUTED,
            &summary.task_preview,
            Face::TEXT,
            w,
        ));
    }
    if !summary.context_summary.is_empty() {
        out.extend(markdown::prefixed(
            "Context: ",
            Face::MUTED,
            &summary.context_summary,
            Face::ACCENT,
            w,
        ));
    }
    out.extend(markdown::literal(&"─".repeat(w.min(80)), Face::SUBTLE, w));

    match summary.status {
        ThoughtStatus::HiddenByProvider => {
            out.extend(markdown::literal(
                "Reasoning tokens were billed, but the provider did not expose plaintext or redacted blocks.",
                Face::MUTED,
                w,
            ));
            return out;
        }
        ThoughtStatus::Pruned => {
            out.extend(markdown::literal(
                "Raw thought blocks were pruned after retention (increase via /thoughts retention <days|unlimited>).",
                Face::MUTED,
                w,
            ));
            return out;
        }
        ThoughtStatus::TempStatsOnly => {
            out.extend(markdown::literal(
                "Temporary mode (/temp): only quantitative statistics were persisted.",
                Face::MUTED,
                w,
            ));
            return out;
        }
        ThoughtStatus::Available => {}
    }

    let Some(detail) = detail else {
        out.extend(markdown::literal(
            "Loading thought detail...",
            Face::MUTED,
            w,
        ));
        return out;
    };

    let mut redacted_idx = 0usize;
    for (idx, block) in detail.blocks.iter().enumerate() {
        if idx > 0 {
            out.push(Vec::new());
        }
        match block {
            ThoughtBlock::Plain { text, .. } => {
                let cleaned = markdown::clean_cow(text);
                for raw_line in cleaned.split('\n') {
                    for wrapped in markdown::literal(raw_line, Face::THOUGHT, w) {
                        let joined: String = wrapped.iter().map(|s| s.text.as_str()).collect();
                        out.push(highlight_query_line(&joined, query, Face::THOUGHT));
                    }
                }
            }
            ThoughtBlock::Redacted { data } => {
                redacted_idx += 1;
                let hash = digest(data.as_bytes());
                let short_hash = &hash[..12.min(hash.len())];
                out.extend(markdown::literal(
                    &format!(
                        "[Redacted Thinking #{redacted_idx} · {} bytes · encrypted by provider]",
                        data.len()
                    ),
                    Face::HEADING,
                    w,
                ));
                out.extend(markdown::literal(
                    &format!("Opaque encrypted payload stored locally (sha256:{short_hash}…). Press 'r' to toggle raw."),
                    Face::MUTED,
                    w,
                ));
                if show_raw_redacted && !data.is_empty() {
                    out.extend(markdown::literal(data, Face::SUBTLE, w));
                }
            }
        }
    }
    if detail.blocks.is_empty() {
        out.extend(markdown::literal("(empty thought blocks)", Face::MUTED, w));
    }
    out
}

pub(crate) fn format_stats_plain(stats: &ThoughtStatsRecord) -> Vec<String> {
    format_stats_lines(stats, 100, usize::MAX)
        .into_iter()
        .map(|line| line.into_iter().map(|span| span.text).collect::<String>())
        .collect()
}

pub(super) fn format_stats_lines(
    stats: &ThoughtStatsRecord,
    width: usize,
    selected_outlier: usize,
) -> Vec<markdown::Line> {
    let w = width.max(20);
    let mut out = Vec::new();
    let total_ms = stats
        .thinking_ms
        .saturating_add(stats.answer_ms)
        .saturating_add(stats.tools_ms)
        .max(1);
    let avg_tok = stats.reasoning_tokens.checked_div(stats.steps).unwrap_or(0);
    let think_out_ratio = if stats.output_tokens > 0 {
        stats.reasoning_tokens as f64 / stats.output_tokens as f64
    } else {
        0.0
    };
    let pct_think = (stats.thinking_ms * 100) / total_ms;
    let pct_ans = (stats.answer_ms * 100) / total_ms;
    let pct_tools = (stats.tools_ms * 100) / total_ms;

    out.extend(markdown::literal(
        &format!(
            "Thinking Analytics · {} turns · {} steps · raw retention: {}",
            stats.turns,
            stats.steps,
            if stats.retention_days == 0 {
                "unlimited".to_owned()
            } else {
                format!("{}d", stats.retention_days)
            }
        ),
        Face::HEADING,
        w,
    ));
    out.push(Vec::new());
    out.extend(markdown::literal("Overview", Face::ACCENT_BOLD, w));
    out.extend(markdown::prefixed(
        "· ",
        Face::ACCENT,
        &format!(
            "Reasoning tokens: {}t · avg {}t/step · Think/Out {:.1}x",
            stats.reasoning_tokens, avg_tok, think_out_ratio
        ),
        Face::TEXT,
        w,
    ));
    out.extend(markdown::prefixed(
        "· ",
        Face::ACCENT,
        &format!(
            "Latency split:    think {} ({pct_think}%) · answer {} ({pct_ans}%) · tools {} ({pct_tools}%)",
            fmt_ms(stats.thinking_ms),
            fmt_ms(stats.answer_ms),
            fmt_ms(stats.tools_ms),
        ),
        Face::TEXT,
        w,
    ));
    out.extend(markdown::prefixed(
        "· ",
        Face::ACCENT,
        &format!(
            "Redacted steps:   {} steps ({} blocks · {} bytes stored)",
            stats.redacted_steps, stats.redacted_blocks, stats.redacted_bytes
        ),
        Face::TEXT,
        w,
    ));
    out.extend(markdown::prefixed(
        "· ",
        Face::ACCENT,
        &format!(
            "Friction steps:   {} steps with tool error or retry ({}t reasoning)",
            stats.friction_steps, stats.friction_reasoning_tokens
        ),
        Face::TEXT,
        w,
    ));
    if stats.temp_turns > 0 {
        out.extend(markdown::prefixed(
            "· ",
            Face::ACCENT,
            &format!("Temp turns:       {} turns (stats only)", stats.temp_turns),
            Face::MUTED,
            w,
        ));
    }

    if !stats.by_model.is_empty() {
        out.push(Vec::new());
        out.extend(markdown::literal(
            "Model × Thinking Level",
            Face::ACCENT_BOLD,
            w,
        ));
        let max_tok = stats
            .by_model
            .iter()
            .map(|m| m.reasoning_tokens)
            .max()
            .unwrap_or(1)
            .max(1);
        for m in &stats.by_model {
            let avg_m_tok = m.reasoning_tokens.checked_div(m.steps).unwrap_or(0);
            let avg_t = m.thinking_ms.checked_div(m.steps).unwrap_or(0);
            let avg_a = m.answer_ms.checked_div(m.steps).unwrap_or(0);
            let filled = ((m.reasoning_tokens * 10) / max_tok).clamp(0, 10) as usize;
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
            let row = format!(
                "  {:<20} {:<7} {:>4} steps · avg {:>5}t · {}/{} · {}",
                clip(&m.model, 20),
                clip(&m.thinking_level, 7),
                m.steps,
                avg_m_tok,
                fmt_ms(avg_t),
                fmt_ms(avg_a),
                bar,
            );
            out.extend(markdown::literal(&row, Face::TEXT, w));
        }
    }

    if !stats.top_outliers.is_empty() {
        out.push(Vec::new());
        out.extend(markdown::literal(
            "Top Outliers (↑↓ + Enter to inspect)",
            Face::ACCENT_BOLD,
            w,
        ));
        for (idx, item) in stats.top_outliers.iter().enumerate() {
            let marker = if idx == selected_outlier {
                "› "
            } else {
                "  "
            };
            let tok = item
                .reasoning_tokens
                .map(|t| format!("{t}t"))
                .unwrap_or_else(|| format!("{}c", item.plain_chars));
            let flags = match (item.had_tool_error, item.had_retry, item.redacted_count > 0) {
                (true, _, _) => " !err",
                (_, true, _) => " !retry",
                (_, _, true) => " redacted",
                _ => "",
            };
            let label = format!(
                "{marker}{}. [step {} · {tok} · think {}/ans {}{flags}] {}",
                idx + 1,
                item.step,
                fmt_ms(item.timing.thinking_ms),
                fmt_ms(item.timing.answer_ms),
                if item.task_preview.is_empty() {
                    if item.temp_chat {
                        "(/temp stats only)".into()
                    } else {
                        item.id.clone()
                    }
                } else {
                    clip(&item.task_preview, 44)
                }
            );
            let face = if idx == selected_outlier {
                Face::ACCENT_BOLD
            } else {
                Face::TEXT
            };
            out.extend(markdown::literal(&label, face, w));
        }
    }
    out
}

pub(super) fn render_thoughts_overlay(
    view: &ThoughtsViewState,
    canvas: &mut Canvas<'_>,
    rect: Rect,
    _hit_map: &mut HitMap,
    theme: &Theme,
) -> Option<(u16, u16)> {
    let rows = usize::from(rect.h);
    let w = usize::from(rect.w);
    if rows < 3 || w < 20 {
        return None;
    }
    canvas.clear(theme.text.into(), theme.background.into());
    let body_rows = rows.saturating_sub(2);

    // Header row
    let header_left = match view.mode {
        ThoughtsViewMode::Browser => format!(
            " Thoughts · {} ({} steps · {})",
            view.scope_label,
            view.total,
            retention_badge(view.retention_days)
        ),
        ThoughtsViewMode::Stats => format!(
            " Thoughts Analytics · {} ({})",
            view.scope_label,
            retention_badge(view.retention_days)
        ),
    };
    let header_right = match view.mode {
        ThoughtsViewMode::Browser => "[/ search · s stats · Esc] ",
        ThoughtsViewMode::Stats => "[b browser · Esc] ",
    };
    let right_w = header_right.width();
    let left_clipped = clip(&header_left, w.saturating_sub(right_w + 1));
    let pad = w.saturating_sub(left_clipped.width() + right_w);
    let header_spans = vec![
        Span {
            text: left_clipped,
            face: Face::ACCENT_BOLD,
        },
        Span {
            text: " ".repeat(pad),
            face: Face::MUTED,
        },
        Span {
            text: header_right.to_owned(),
            face: Face::MUTED,
        },
    ];
    canvas.draw_line_padded(0, 0, &header_spans, theme, false, rect.w);

    // Body
    match view.mode {
        ThoughtsViewMode::Stats => {
            let lines = match view.stats.as_ref() {
                Some(stats) => {
                    format_stats_lines(stats, w.saturating_sub(2), view.stats_selected_outlier)
                }
                None => markdown::literal("Loading thinking analytics...", Face::MUTED, w),
            };
            let max_scroll = lines.len().saturating_sub(body_rows);
            let start = view.stats_scroll.min(max_scroll);
            for i in 0..body_rows {
                let y = 1 + i as u16;
                let line = lines.get(start + i).map(Vec::as_slice).unwrap_or(&[]);
                let mut padded = vec![Span {
                    text: " ".into(),
                    face: Face::TEXT,
                }];
                padded.extend_from_slice(line);
                canvas.draw_line_padded(0, y, &padded, theme, false, rect.w);
            }
        }
        ThoughtsViewMode::Browser => {
            let query = view
                .search_input
                .as_deref()
                .or(view.filter.query.as_deref());
            let detail_lines = render_detail_lines(
                view.detail.as_ref(),
                view.selected_summary(),
                if w >= 100 {
                    (w * 58 / 100).saturating_sub(2)
                } else {
                    w.saturating_sub(2)
                },
                query,
                view.show_raw_redacted,
            );
            if w >= 100 {
                let left_w = (w * 42 / 100).max(28);
                let div_x = left_w as u16;
                let right_start = div_x + 1;
                let right_w = w.saturating_sub(left_w + 1);
                let list_scroll = view.selected.saturating_sub(body_rows.saturating_sub(1));
                let max_detail_scroll = detail_lines.len().saturating_sub(body_rows);
                let d_start = view.detail_scroll.min(max_detail_scroll);

                canvas.draw_vline(
                    div_x,
                    1,
                    body_rows as u16,
                    '│',
                    theme.subtle.into(),
                    theme.background.into(),
                );
                let mut left_canvas = canvas.sub(Rect::new(0, 1, left_w as u16, body_rows as u16));
                for i in 0..body_rows {
                    let y = i as u16;
                    let left_line = if let Some(item) = view.items.get(list_scroll + i) {
                        let is_sel = list_scroll + i == view.selected;
                        let marker = if is_sel { "› " } else { "  " };
                        let tok = item
                            .reasoning_tokens
                            .map(|t| format!("{t}t"))
                            .unwrap_or_else(|| format!("{}c", item.plain_chars));
                        let badge = if item.had_tool_error || item.had_retry {
                            " !"
                        } else if item.redacted_count > 0 {
                            " [R]"
                        } else if item.status == ThoughtStatus::TempStatsOnly {
                            " [T]"
                        } else if item.status == ThoughtStatus::Pruned {
                            " [P]"
                        } else {
                            ""
                        };
                        let label = format!(
                            "{marker}s{} · {} · {tok}{badge} {}",
                            item.step,
                            fmt_ms(item.timing.thinking_ms),
                            if !item.snippet.is_empty() {
                                item.snippet.as_str()
                            } else if !item.task_preview.is_empty() {
                                item.task_preview.as_str()
                            } else {
                                item.model.as_str()
                            }
                        );
                        vec![Span {
                            text: clip(&label, left_w),
                            face: if is_sel {
                                Face::ACCENT_BOLD
                            } else {
                                Face::TEXT
                            },
                        }]
                    } else if i == 0 && view.items.is_empty() {
                        vec![Span {
                            text: clip("  (no recorded thoughts match)", left_w),
                            face: Face::MUTED,
                        }]
                    } else {
                        Vec::new()
                    };
                    left_canvas.draw_line_padded(0, y, &left_line, theme, false, left_w as u16);
                }
                let mut right_canvas =
                    canvas.sub(Rect::new(right_start, 1, right_w as u16, body_rows as u16));
                for i in 0..body_rows {
                    let y = i as u16;
                    let right_line = detail_lines
                        .get(d_start + i)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let mut padded_right = vec![Span {
                        text: " ".into(),
                        face: Face::TEXT,
                    }];
                    padded_right.extend_from_slice(right_line);
                    right_canvas.draw_line_padded(
                        0,
                        y,
                        &padded_right,
                        theme,
                        false,
                        right_w as u16,
                    );
                }
            } else if view.narrow_show_detail {
                let max_detail_scroll = detail_lines.len().saturating_sub(body_rows);
                let d_start = view.detail_scroll.min(max_detail_scroll);
                for i in 0..body_rows {
                    let y = 1 + i as u16;
                    let line = detail_lines
                        .get(d_start + i)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let mut padded = vec![Span {
                        text: " ".into(),
                        face: Face::TEXT,
                    }];
                    padded.extend_from_slice(line);
                    canvas.draw_line_padded(0, y, &padded, theme, false, rect.w);
                }
            } else {
                let list_scroll = view.selected.saturating_sub(body_rows.saturating_sub(1));
                for i in 0..body_rows {
                    let y = 1 + i as u16;
                    let line = if let Some(item) = view.items.get(list_scroll + i) {
                        let is_sel = list_scroll + i == view.selected;
                        let marker = if is_sel { "› " } else { "  " };
                        let tok = item
                            .reasoning_tokens
                            .map(|t| format!("{t}t"))
                            .unwrap_or_else(|| format!("{}c", item.plain_chars));
                        let label = format!(
                            "{marker}s{} · {} · {tok} · {}",
                            item.step,
                            fmt_ms(item.timing.thinking_ms),
                            if !item.task_preview.is_empty() {
                                item.task_preview.as_str()
                            } else {
                                item.model.as_str()
                            }
                        );
                        vec![Span {
                            text: clip(&label, w),
                            face: if is_sel {
                                Face::ACCENT_BOLD
                            } else {
                                Face::TEXT
                            },
                        }]
                    } else if i == 0 && view.items.is_empty() {
                        vec![Span {
                            text: clip("  (no recorded thoughts match)", w),
                            face: Face::MUTED,
                        }]
                    } else {
                        Vec::new()
                    };
                    canvas.draw_line_padded(0, y, &line, theme, false, rect.w);
                }
            }
        }
    }

    // Footer row
    let yf = rect.h.saturating_sub(1);
    let footer_text = if let Some(ref q) = view.search_input {
        format!(" Search: {q}▏  (Enter apply · Esc cancel)")
    } else if view.mode == ThoughtsViewMode::Stats {
        " ↑↓ outlier · Enter inspect · PgUp/Dn scroll · b browser · Esc close".into()
    } else {
        " ↑↓ select · Alt+↑↓ scroll · / search · r raw redacted · y copy · g conv · s stats · Esc"
            .into()
    };
    let footer_spans = vec![Span {
        text: clip(&footer_text, w),
        face: if view.search_input.is_some() {
            Face::ACCENT_BOLD
        } else {
            Face::MUTED
        },
    }];
    canvas.draw_line_padded(0, yf, &footer_spans, theme, false, rect.w);
    None
}
