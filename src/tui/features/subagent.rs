//! Unified subagent configuration (`/subagent` / `/sa`): per-mode routing, runtime limits,
//! global defaults, and interactive TUI overlay (`SubagentConfigOverlay`).
use super::CommandSpec;
use crate::{
    rpc::{client::RpcRequest, pb},
    store::{
        SubagentConfig, SubagentDefaults, SubagentModeConfig, DEFAULT_SUBAGENT_GRACE_TIMEOUT_SECS,
        DEFAULT_SUBAGENT_IDLE_TIMEOUT_SECS, DEFAULT_SUBAGENT_RETENTION_SECS,
        DEFAULT_SUBAGENT_STUCK_ERROR_LIMIT, DEFAULT_SUBAGENT_STUCK_REPEAT_LIMIT,
    },
    tools::SubagentMode,
    tui::{
        canvas::{Canvas, StyleBits},
        features::models::{ModelPickerItem, ModelPickerOverlay},
        hit_map::HitMap,
        layout::{Placement, Rect},
        model_picker::{self, ModelChoice},
        reducer::{EffectSink, State},
        theme::Theme,
        transcript::clip,
        ui::{
            overlay::Overlay,
            simple_menu::{list_nav_key, move_index, render_simple_list, simple_list_placement},
        },
        worker::{Command, RpcTag},
    },
};
use crossterm::event::{self, KeyCode, KeyModifiers};
use unicode_width::UnicodeWidthStr;

fn pad_display_width(text: &str, width: usize) -> String {
    let clipped = clip(text, width);
    let used = UnicodeWidthStr::width(clipped.as_str());
    if used >= width {
        clipped
    } else {
        format!("{clipped}{}", " ".repeat(width - used))
    }
}

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/subagent",
    aliases: &["/sa"],
    summary: "Configure subagent routing & runtime limits (status|route|limit|fallback|reset)",
    subcommands: &["status", "route", "limit", "fallback", "reset"],
    run: run_subagent,
};

pub(in crate::tui) const SUBAGENT_MODES: [SubagentMode; 4] = SubagentMode::ALL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum LimitsTarget {
    Mode(SubagentMode),
    Defaults,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum ResetTarget {
    Mode(SubagentMode),
    Defaults,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum LimitPatch {
    MaxSteps(Option<u32>),
    IdleTimeout(Option<u64>),
    GraceTimeout(Option<u64>),
    StuckRepeat(Option<u32>),
    StuckError(Option<u32>),
    Retention(Option<u64>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SubagentConfigMutation {
    SetRoute {
        mode: SubagentMode,
        account_id: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
    },
    SetLimits {
        target: LimitsTarget,
        patches: Vec<LimitPatch>,
    },
    Fallback(bool),
    Reset(ResetTarget),
}

#[derive(Clone, Debug, PartialEq)]
pub(in crate::tui) struct SubagentAccountOption {
    pub id: String,
    pub provider: String,
    pub label: Option<String>,
    pub state: String,
    pub logged_in: bool,
    pub is_api: bool,
    pub credentials_configured: bool,
    pub saved_model: Option<String>,
    pub saved_thinking: Option<String>,
    pub catalog: Option<pb::ModelCatalog>,
}

fn resolve_catalog_model_label<'a>(catalog: Option<&'a pb::ModelCatalog>, id: &'a str) -> &'a str {
    catalog
        .and_then(|c| c.models.iter().find(|m| m.mode_id == id))
        .map(model_picker::name)
        .unwrap_or(id)
}

fn resolve_catalog_thinking_label<'a>(
    catalog: Option<&'a pb::ModelCatalog>,
    id: &'a str,
) -> &'a str {
    catalog
        .and_then(|c| {
            c.model_thinking
                .values()
                .flat_map(|t| t.options.iter())
                .chain(c.thinking.iter())
                .find(|v| v.level == id || v.label == id)
        })
        .map(|v| v.label.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(id)
}

impl SubagentAccountOption {
    pub(in crate::tui) fn warning_tag(&self) -> Option<&'static str> {
        if self.state == "paused" {
            return Some("⚠ paused");
        }
        if self.is_api {
            if !self.credentials_configured {
                return Some("⚠ no credentials");
            }
        } else if !self.logged_in {
            return Some("⚠ login needed");
        }
        None
    }

    pub(in crate::tui) fn model_label<'a>(&'a self, id: &'a str) -> &'a str {
        resolve_catalog_model_label(self.catalog.as_ref(), id)
    }

    pub(in crate::tui) fn thinking_label<'a>(&'a self, id: &'a str) -> &'a str {
        resolve_catalog_thinking_label(self.catalog.as_ref(), id)
    }
}

pub(in crate::tui) fn format_duration_compact(secs: u64) -> String {
    if secs == 0 {
        return "off".to_owned();
    }
    if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

pub(in crate::tui) fn format_limit_u32(val: u32) -> String {
    if val == 0 {
        "off".to_owned()
    } else {
        val.to_string()
    }
}

/// Parses a human-friendly duration value: `600`, `600s`, `10m`, `1h`, `off`/`none`/`0` (`Some(0)`),
/// or `inherit`/`default` (`None`).
pub(in crate::tui) fn parse_duration_override(raw: &str) -> Result<Option<u64>, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("empty duration value".into());
    }
    if matches!(s.as_str(), "inherit" | "default") {
        return Ok(None);
    }
    if matches!(s.as_str(), "off" | "none" | "0" | "unlimited") {
        return Ok(Some(0));
    }
    if let Some(num) = s.strip_suffix('h') {
        let v: u64 = num
            .parse()
            .map_err(|_| format!("invalid hour duration '{raw}'"))?;
        return Ok(Some(v.saturating_mul(3600)));
    }
    if let Some(num) = s.strip_suffix('m') {
        let v: u64 = num
            .parse()
            .map_err(|_| format!("invalid minute duration '{raw}'"))?;
        return Ok(Some(v.saturating_mul(60)));
    }
    if let Some(num) = s.strip_suffix('s') {
        let v: u64 = num
            .parse()
            .map_err(|_| format!("invalid second duration '{raw}'"))?;
        return Ok(Some(v));
    }
    let v: u64 = s
        .parse()
        .map_err(|_| format!("invalid duration '{raw}' (use e.g. 90s, 10m, 1h, off, inherit)"))?;
    Ok(Some(v))
}

/// Parses an integer limit override (`allow_off` controls whether `off`/`none`/`0` is accepted).
pub(in crate::tui) fn parse_u32_override(
    raw: &str,
    allow_off: bool,
) -> Result<Option<u32>, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("empty numeric value".into());
    }
    if matches!(s.as_str(), "inherit" | "default") {
        return Ok(None);
    }
    if allow_off && matches!(s.as_str(), "off" | "none" | "0" | "unlimited") {
        return Ok(Some(0));
    }
    let v: u32 = s.parse().map_err(|_| format!("invalid integer '{raw}'"))?;
    if !allow_off && v == 0 {
        return Err("must be >= 1 (or 'inherit')".into());
    }
    Ok(Some(v))
}

pub(in crate::tui) enum SubagentStep {
    Master,
    PickAccount {
        mode: SubagentMode,
        selected: usize,
    },
    PickModel {
        mode: SubagentMode,
        account_id: String,
        picker: ModelPickerOverlay,
    },
    EditLimits {
        target: LimitsTarget,
        selected: usize,
        editing: Option<String>,
    },
}

pub(in crate::tui) struct SubagentConfigOverlay {
    pub config: SubagentConfig,
    pub selected: usize,
    pub accounts: Vec<SubagentAccountOption>,
    pub step: SubagentStep,
    pub loading_models: bool,
}

impl SubagentConfigOverlay {
    pub(in crate::tui) fn new(
        config: SubagentConfig,
        accounts: Vec<SubagentAccountOption>,
    ) -> Self {
        Self {
            config,
            selected: 0,
            accounts,
            step: SubagentStep::Master,
            loading_models: false,
        }
    }

    pub(in crate::tui) fn selected_mode(&self) -> SubagentMode {
        SUBAGENT_MODES[self.selected.min(SUBAGENT_MODES.len() - 1)]
    }

    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        match &mut self.step {
            SubagentStep::Master => move_index(&mut self.selected, SUBAGENT_MODES.len(), up),
            SubagentStep::PickAccount { selected, .. } => {
                let len = self.accounts.len() + 2; // inherit + accounts + "+ Add account..."
                move_index(selected, len, up);
            }
            SubagentStep::PickModel { picker, .. } => picker.move_selection(up),
            SubagentStep::EditLimits {
                selected, editing, ..
            } => {
                if editing.is_none() {
                    move_index(selected, 5, up);
                }
            }
        }
    }

    pub(in crate::tui) fn placement(&self, workspace: Rect) -> Placement {
        match &self.step {
            SubagentStep::Master => {
                // title (1) + 4 modes + divider (1) + defaults (1) + footer (1) = 8 rows
                Placement::BottomAnchored {
                    max_h: (SUBAGENT_MODES.len() as u16 + 4).min(workspace.h),
                }
            }
            SubagentStep::PickAccount { .. } => simple_list_placement(self.accounts.len() + 2),
            SubagentStep::PickModel { picker, .. } => picker.placement(workspace),
            SubagentStep::EditLimits { .. } => simple_list_placement(5),
        }
    }

    fn mode_badge(mode: SubagentMode) -> &'static str {
        match mode {
            SubagentMode::Explore => "[parallel · read/web]",
            SubagentMode::Review => "[parallel · review]",
            SubagentMode::Verify => "[sequential · shell]",
            SubagentMode::Edit => "[scoped-parallel · full]",
        }
    }

    fn account_warning(&self, account_id: &str) -> Option<&'static str> {
        match self.accounts.iter().find(|a| a.id == account_id) {
            Some(acct) => acct.warning_tag(),
            None => Some("⚠ missing"),
        }
    }

    fn master_column_widths(&self, avail_w: usize) -> (usize, usize, usize, usize) {
        let mut steps_w = 3usize;
        let mut idle_w = 4usize;
        let mut tail_w = 0usize;
        for m in SUBAGENT_MODES {
            let resolved = self.config.resolve_limits(m);
            steps_w = steps_w.max(resolved.max_steps.to_string().len());
            idle_w = idle_w.max(format_duration_compact(resolved.idle_timeout_secs).len());
            let badge_w = UnicodeWidthStr::width(Self::mode_badge(m));
            let warn_w = self
                .config
                .mode_config(m)
                .filter(|c| c.has_route())
                .and_then(|entry| self.account_warning(entry.account_id.as_deref().unwrap_or("")))
                .map(|w| 1 + UnicodeWidthStr::width(w))
                .unwrap_or(0);
            tail_w = tail_w.max(badge_w + warn_w);
        }
        // "steps:" (6) + steps_w + " idle:" (6) + idle_w
        let limits_w = 6 + steps_w + 6 + idle_w;
        // name(7) + 4 two-space gaps(8) + limits_w + tail_w
        let fixed_w = 7 + 8 + limits_w + tail_w;
        let flex = avail_w.saturating_sub(fixed_w);
        let acct_w = ((flex * 38) / 100).clamp(7, 14);
        let model_w = flex.saturating_sub(acct_w).max(8);
        (acct_w, model_w, steps_w, idle_w)
    }

    pub(in crate::tui) fn master_row_label_for_width(
        &self,
        mode: SubagentMode,
        avail_w: usize,
    ) -> String {
        let badge = Self::mode_badge(mode);
        let name = format!("{:<7}", mode.as_str());
        let (acct_w, model_w, steps_w, idle_w) = self.master_column_widths(avail_w);
        let resolved = self.config.resolve_limits(mode);
        let limits_col = format!(
            "steps:{:<steps_w$} idle:{:<idle_w$}",
            resolved.max_steps,
            format_duration_compact(resolved.idle_timeout_secs),
        );
        let entry_opt = self.config.mode_config(mode).filter(|c| c.has_route());
        let (acct_raw, model_raw, warn) = match entry_opt {
            None => ("inherit".to_owned(), "(main)".to_owned(), String::new()),
            Some(entry) => {
                let acct_id = entry.account_id.as_deref().unwrap_or("");
                let acct_opt = self.accounts.iter().find(|a| a.id == acct_id);
                let resolve_m =
                    |id: &str| acct_opt.map(|a| a.model_label(id)).unwrap_or(id).to_owned();
                let resolve_t = |id: &str| {
                    acct_opt
                        .map(|a| a.thinking_label(id))
                        .unwrap_or(id)
                        .to_owned()
                };
                let saved_model = acct_opt
                    .and_then(|a| a.saved_model.as_deref())
                    .map(&resolve_m);
                let model_part = match (&entry.model, &entry.thinking) {
                    (Some(m), Some(t)) => format!("{} ({})", resolve_m(m), resolve_t(t)),
                    (Some(m), None) => resolve_m(m),
                    (None, Some(t)) => match saved_model.as_deref() {
                        Some(s) => format!("default ({s}, {})", resolve_t(t)),
                        None => format!("default ({})", resolve_t(t)),
                    },
                    (None, None) => match saved_model.as_deref() {
                        Some(s) => format!("default ({s})"),
                        None => "default".to_owned(),
                    },
                };
                let warn = self
                    .account_warning(acct_id)
                    .map(|w| format!(" {w}"))
                    .unwrap_or_default();
                (acct_id.to_owned(), model_part, warn)
            }
        };
        let acct_col = pad_display_width(&acct_raw, acct_w);
        let model_col = pad_display_width(&model_raw, model_w);
        format!("{name}  {acct_col}  {model_col}  {limits_col}  {badge}{warn}")
    }

    fn pick_account_rows(&self, mode: SubagentMode) -> Vec<String> {
        let current = self
            .config
            .mode_config(mode)
            .and_then(|r| r.account_id.as_deref());
        let mut rows = Vec::with_capacity(self.accounts.len() + 2);
        let inherit_mark = if current.is_none() { " (current)" } else { "" };
        rows.push(format!("inherit  (follows main session){inherit_mark}"));
        for acct in &self.accounts {
            let cur = if current == Some(acct.id.as_str()) {
                " (current)"
            } else {
                ""
            };
            let label = acct
                .label
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" · {s}"))
                .unwrap_or_default();
            let warn = acct
                .warning_tag()
                .map(|w| format!("  {w}"))
                .unwrap_or_default();
            rows.push(format!(
                "{:<16}  {}{label}{warn}{cur}",
                acct.id, acct.provider
            ));
        }
        rows.push("+ Add account...".to_owned());
        rows
    }

    pub(in crate::tui) fn edit_limits_entries(
        &self,
        target: LimitsTarget,
        selected: usize,
        editing: Option<&str>,
    ) -> Vec<(&'static str, String, &'static str)> {
        let fmt_opt_dur = |ov: Option<u64>, eff: u64| match ov {
            Some(v) => format_duration_compact(v),
            None => format!("inherit ({})", format_duration_compact(eff)),
        };
        let fmt_opt_u32 = |ov: Option<u32>, eff: u32| match ov {
            Some(v) => format_limit_u32(v),
            None => format!("inherit ({})", format_limit_u32(eff)),
        };
        let mut items: Vec<(&'static str, String, &'static str)> = match target {
            LimitsTarget::Mode(mode) => {
                let m = self.config.mode_config(mode);
                let eff = self.config.resolve_limits(mode);
                vec![
                    (
                        "Max steps",
                        match m.and_then(|c| c.max_steps) {
                            Some(v) => v.to_string(),
                            None => format!("inherit ({})", eff.max_steps),
                        },
                        "Max LLM/tool steps per run (1-200)",
                    ),
                    (
                        "Idle timeout",
                        fmt_opt_dur(m.and_then(|c| c.idle_timeout_secs), eff.idle_timeout_secs),
                        "Abort after this much idle time (0=off)",
                    ),
                    (
                        "Grace timeout",
                        fmt_opt_dur(m.and_then(|c| c.grace_timeout_secs), eff.grace_timeout_secs),
                        "Extra time to summarize on stop (0=off)",
                    ),
                    (
                        "Stuck repeat",
                        fmt_opt_u32(m.and_then(|c| c.stuck_repeat_limit), eff.stuck_repeat_limit),
                        "Stop after N identical tool calls (0=off)",
                    ),
                    (
                        "Stuck errors",
                        fmt_opt_u32(m.and_then(|c| c.stuck_error_limit), eff.stuck_error_limit),
                        "Stop after N consecutive errors (0=off)",
                    ),
                ]
            }
            LimitsTarget::Defaults => {
                let d = &self.config.defaults;
                vec![
                    (
                        "Idle timeout",
                        fmt_opt_dur(
                            d.idle_timeout_secs,
                            d.idle_timeout_secs
                                .unwrap_or(DEFAULT_SUBAGENT_IDLE_TIMEOUT_SECS),
                        ),
                        "Abort after this much idle time (0=off)",
                    ),
                    (
                        "Grace timeout",
                        fmt_opt_dur(
                            d.grace_timeout_secs,
                            d.grace_timeout_secs
                                .unwrap_or(DEFAULT_SUBAGENT_GRACE_TIMEOUT_SECS),
                        ),
                        "Extra time to summarize on stop (0=off)",
                    ),
                    (
                        "Stuck repeat",
                        fmt_opt_u32(
                            d.stuck_repeat_limit,
                            d.stuck_repeat_limit
                                .unwrap_or(DEFAULT_SUBAGENT_STUCK_REPEAT_LIMIT),
                        ),
                        "Stop after N identical tool calls (0=off)",
                    ),
                    (
                        "Stuck errors",
                        fmt_opt_u32(
                            d.stuck_error_limit,
                            d.stuck_error_limit
                                .unwrap_or(DEFAULT_SUBAGENT_STUCK_ERROR_LIMIT),
                        ),
                        "Stop after N consecutive errors (0=off)",
                    ),
                    (
                        "Retention",
                        fmt_opt_dur(
                            d.retention_secs,
                            d.retention_secs.unwrap_or(DEFAULT_SUBAGENT_RETENTION_SECS),
                        ),
                        "Keep finished subagent for resume (0=off)",
                    ),
                ]
            }
        };
        if let Some(buf) = editing {
            if let Some((_, val, _)) = items.get_mut(selected) {
                *val = format!("[{buf}▏] (Enter save · Esc cancel)");
            }
        }
        items
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if rect.is_empty() {
            return None;
        }
        match &self.step {
            SubagentStep::Master => {
                let w = usize::from(rect.w);
                canvas.clear(theme.text.into(), theme.background.into());
                let title = " Subagent Config · ↑↓ move · Enter route · l limits · g defaults · f fallback · d reset · R all · Esc close";
                canvas.draw_str(
                    0,
                    0,
                    &clip(title, w),
                    theme.accent.into(),
                    theme.background.into(),
                    StyleBits::NONE,
                );
                for (idx, mode) in SUBAGENT_MODES.iter().enumerate() {
                    let y = 1 + idx as u16;
                    if y >= rect.h {
                        break;
                    }
                    let is_selected = idx == self.selected;
                    let marker = if is_selected { "›" } else { " " };
                    let text = clip(
                        &format!(
                            " {marker} {}",
                            self.master_row_label_for_width(*mode, w.saturating_sub(3))
                        ),
                        w,
                    );
                    let (fg, bg) = if is_selected {
                        (theme.selected_text.into(), theme.selected_background.into())
                    } else {
                        (theme.text.into(), theme.background.into())
                    };
                    canvas.draw_str(0, y, &text, fg, bg, StyleBits::NONE);
                }
                let div_y = 1 + SUBAGENT_MODES.len() as u16;
                if div_y < rect.h {
                    let line = format!(" {}", "─".repeat(w.saturating_sub(2)));
                    canvas.draw_str(
                        0,
                        div_y,
                        &clip(&line, w),
                        theme.muted.into(),
                        theme.background.into(),
                        StyleBits::NONE,
                    );
                }
                let defaults_y = div_y + 1;
                if defaults_y < rect.h {
                    let d = &self.config.defaults;
                    let idle = format_duration_compact(
                        d.idle_timeout_secs
                            .unwrap_or(DEFAULT_SUBAGENT_IDLE_TIMEOUT_SECS),
                    );
                    let grace = format_duration_compact(
                        d.grace_timeout_secs
                            .unwrap_or(DEFAULT_SUBAGENT_GRACE_TIMEOUT_SECS),
                    );
                    let repeat = format_limit_u32(
                        d.stuck_repeat_limit
                            .unwrap_or(DEFAULT_SUBAGENT_STUCK_REPEAT_LIMIT),
                    );
                    let err = format_limit_u32(
                        d.stuck_error_limit
                            .unwrap_or(DEFAULT_SUBAGENT_STUCK_ERROR_LIMIT),
                    );
                    let retention = format_duration_compact(
                        d.retention_secs.unwrap_or(DEFAULT_SUBAGENT_RETENTION_SECS),
                    );
                    let fb = if self.config.fallback_to_parent {
                        "[x] on"
                    } else {
                        "[ ] off"
                    };
                    let summary = format!(
                        " Defaults: idle {idle} · grace {grace} · repeat {repeat} · err {err} · retention {retention} · fallback {fb}"
                    );
                    canvas.draw_str(
                        0,
                        defaults_y,
                        &clip(&summary, w),
                        theme.text.into(),
                        theme.background.into(),
                        StyleBits::NONE,
                    );
                }
                let foot_y = defaults_y + 1;
                if foot_y < rect.h {
                    let footer = if self.loading_models {
                        " Loading model catalog…"
                    } else {
                        " Saved to ~/.volvoxcode/settings.json"
                    };
                    canvas.draw_str(
                        0,
                        foot_y,
                        &clip(footer, w),
                        theme.muted.into(),
                        theme.background.into(),
                        StyleBits::NONE,
                    );
                }
                None
            }
            SubagentStep::PickAccount { mode, selected } => {
                let title = if self.loading_models {
                    format!(
                        "Subagent [{}] account · Loading model catalog… · Esc back",
                        mode.as_str()
                    )
                } else {
                    format!(
                        "Subagent [{}] account · ↑↓/jk move · Enter select · Esc back",
                        mode.as_str()
                    )
                };
                let owned = self.pick_account_rows(*mode);
                let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
                render_simple_list(
                    &title, false, &refs, *selected, canvas, rect, hit_map, theme,
                )
            }
            SubagentStep::PickModel { picker, .. } => picker.render(canvas, rect, hit_map, theme),
            SubagentStep::EditLimits {
                target,
                selected,
                editing,
            } => {
                let w = usize::from(rect.w);
                canvas.clear(theme.text.into(), theme.background.into());
                let label = match target {
                    LimitsTarget::Mode(m) => format!("Subagent [{}] limits", m.as_str()),
                    LimitsTarget::Defaults => "Subagent global defaults".to_owned(),
                };
                let title =
                    format!(" {label} · ↑↓ move · ←→ preset · Enter type · d inherit · Esc back");
                canvas.draw_str(
                    0,
                    0,
                    &clip(&title, w),
                    theme.accent.into(),
                    theme.background.into(),
                    StyleBits::NONE,
                );
                const KEY_W: usize = 14;
                const VAL_W: usize = 16;
                let entries = self.edit_limits_entries(*target, *selected, editing.as_deref());
                for (idx, (key, val, help)) in entries.iter().enumerate() {
                    let y = 1 + idx as u16;
                    if y >= rect.h {
                        break;
                    }
                    let is_selected = idx == *selected;
                    let marker = if is_selected { "›" } else { " " };
                    let (fg, bg) = if is_selected {
                        (theme.selected_text.into(), theme.selected_background.into())
                    } else {
                        (theme.text.into(), theme.background.into())
                    };
                    let val_col = if UnicodeWidthStr::width(val.as_str()) > VAL_W {
                        val.clone()
                    } else {
                        pad_display_width(val, VAL_W)
                    };
                    let left = format!(" {marker} {}  {val_col}", pad_display_width(key, KEY_W));
                    let left_clipped = clip(&left, w);
                    let left_used = UnicodeWidthStr::width(left_clipped.as_str());
                    canvas.draw_str(0, y, &left_clipped, fg, bg, StyleBits::NONE);
                    let help_x = left_used + 2;
                    if help_x < w {
                        canvas.draw_str(left_used as u16, y, "  ", fg, bg, StyleBits::NONE);
                        let help_fg = if is_selected { fg } else { theme.muted.into() };
                        let help_text = clip(help, w - help_x);
                        canvas.draw_str(help_x as u16, y, &help_text, help_fg, bg, StyleBits::NONE);
                    }
                }
                None
            }
        }
    }
}

fn parse_mode(raw: &str) -> Option<SubagentMode> {
    SubagentMode::parse(raw)
}

fn parse_limit_kv(target: LimitsTarget, token: &str) -> Result<LimitPatch, String> {
    let Some((key, val)) = token.split_once('=') else {
        return Err(format!("expected key=value, got '{token}'"));
    };
    let key_l = key.trim().to_ascii_lowercase();
    match (target, key_l.as_str()) {
        (LimitsTarget::Mode(_), "steps" | "max_steps") => {
            Ok(LimitPatch::MaxSteps(parse_u32_override(val, false)?))
        }
        (_, "idle" | "idle_timeout" | "idle_timeout_secs") => {
            Ok(LimitPatch::IdleTimeout(parse_duration_override(val)?))
        }
        (_, "grace" | "grace_timeout" | "grace_timeout_secs") => {
            Ok(LimitPatch::GraceTimeout(parse_duration_override(val)?))
        }
        (_, "repeat" | "stuck_repeat" | "stuck_repeat_limit") => {
            Ok(LimitPatch::StuckRepeat(parse_u32_override(val, true)?))
        }
        (_, "err" | "error" | "stuck_error" | "stuck_error_limit") => {
            Ok(LimitPatch::StuckError(parse_u32_override(val, true)?))
        }
        (LimitsTarget::Defaults, "retention" | "retention_secs") => {
            Ok(LimitPatch::Retention(parse_duration_override(val)?))
        }
        (LimitsTarget::Mode(_), "retention" | "retention_secs") => {
            Err("'retention' is a global default; use `/subagent limit defaults retention=...`".into())
        }
        (LimitsTarget::Defaults, "steps" | "max_steps") => {
            Err("'steps' is a per-mode limit; use `/subagent limit <mode> steps=...`".into())
        }
        (_, other) => Err(format!(
            "unknown limit key '{other}'. Allowed: steps (mode only), idle, grace, repeat, err, retention (defaults only)"
        )),
    }
}

fn run_subagent(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        state.send(
            sink,
            Command::rpc(
                RpcTag::SubagentConfigOpen,
                RpcRequest::GetSubagentConfig(pb::Empty {}),
            ),
        );
        return false;
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    match parts[0].to_ascii_lowercase().as_str() {
        "status" => {
            state.send(
                sink,
                Command::rpc(
                    RpcTag::SubagentConfigStatus,
                    RpcRequest::GetSubagentConfig(pb::Empty {}),
                ),
            );
        }
        "route" | "set" => {
            if parts.len() < 3 {
                state.log(
                    "Usage: /subagent route <explore|review|verify|edit> <account_id|inherit> [model] [thinking]",
                );
                return false;
            }
            let Some(mode) = parse_mode(parts[1]) else {
                state.error(&format!(
                    "Unknown subagent mode '{}'. Expected: explore, review, verify, or edit.",
                    parts[1]
                ));
                return false;
            };
            let account_id = parts[2].trim();
            if account_id.eq_ignore_ascii_case("inherit") {
                state.send(
                    sink,
                    Command::rpc(
                        RpcTag::SubagentConfigMutate(SubagentConfigMutation::SetRoute {
                            mode,
                            account_id: None,
                            model: None,
                            thinking: None,
                        }),
                        RpcRequest::GetSubagentConfig(pb::Empty {}),
                    ),
                );
                return false;
            }
            if let Some(status) = state.daemon.status.as_ref() {
                if !status.accounts.iter().any(|a| a.id == account_id) {
                    state.log_warning(&format!(
                        "Account '{account_id}' is not currently configured; saving route anyway."
                    ));
                }
            }
            let model = parts
                .get(3)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
                .map(str::to_owned);
            let thinking = parts
                .get(4)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
                .map(str::to_owned);
            state.send(
                sink,
                Command::rpc(
                    RpcTag::SubagentConfigMutate(SubagentConfigMutation::SetRoute {
                        mode,
                        account_id: Some(account_id.to_owned()),
                        model,
                        thinking,
                    }),
                    RpcRequest::GetSubagentConfig(pb::Empty {}),
                ),
            );
        }
        "limit" | "limits" => {
            if parts.len() < 3 {
                state.log(
                    "Usage: /subagent limit <explore|review|verify|edit|defaults> <key=val>...\n  Mode keys: steps, idle, grace, repeat, err\n  Defaults keys: idle, grace, repeat, err, retention",
                );
                return false;
            }
            let target = if parts[1].eq_ignore_ascii_case("defaults") {
                LimitsTarget::Defaults
            } else if let Some(m) = parse_mode(parts[1]) {
                LimitsTarget::Mode(m)
            } else {
                state.error(&format!(
                    "Unknown limit target '{}'. Expected: explore, review, verify, edit, or defaults.",
                    parts[1]
                ));
                return false;
            };
            let mut patches = Vec::new();
            for token in &parts[2..] {
                match parse_limit_kv(target, token) {
                    Ok(p) => patches.push(p),
                    Err(msg) => {
                        state.error(&format!("Invalid limit '{token}': {msg}"));
                        return false;
                    }
                }
            }
            state.send(
                sink,
                Command::rpc(
                    RpcTag::SubagentConfigMutate(SubagentConfigMutation::SetLimits {
                        target,
                        patches,
                    }),
                    RpcRequest::GetSubagentConfig(pb::Empty {}),
                ),
            );
        }
        "reset" | "unset" | "clear" | "rm" => {
            let target = match parts.get(1).copied().map(str::trim) {
                None | Some("all") => ResetTarget::All,
                Some(t) if t.eq_ignore_ascii_case("defaults") => ResetTarget::Defaults,
                Some(t) => match parse_mode(t) {
                    Some(m) => ResetTarget::Mode(m),
                    None => {
                        state.error(&format!(
                            "Unknown reset target '{t}'. Expected: explore, review, verify, edit, defaults, or all."
                        ));
                        return false;
                    }
                },
            };
            state.send(
                sink,
                Command::rpc(
                    RpcTag::SubagentConfigMutate(SubagentConfigMutation::Reset(target)),
                    RpcRequest::GetSubagentConfig(pb::Empty {}),
                ),
            );
        }
        "fallback" => {
            let Some(val) = parts.get(1).copied() else {
                state.log("Usage: /subagent fallback <on|off>");
                return false;
            };
            let enabled = match val.to_ascii_lowercase().as_str() {
                "on" | "true" | "1" | "yes" => true,
                "off" | "false" | "0" | "no" => false,
                _ => {
                    state.error(&format!(
                        "Invalid fallback value '{val}'. Expected: on or off."
                    ));
                    return false;
                }
            };
            state.send(
                sink,
                Command::rpc(
                    RpcTag::SubagentConfigMutate(SubagentConfigMutation::Fallback(enabled)),
                    RpcRequest::GetSubagentConfig(pb::Empty {}),
                ),
            );
        }
        other => {
            state.error(&format!(
                "Unknown /subagent subcommand '{other}'. Use: /subagent [status|route|limit|fallback|reset]"
            ));
        }
    }
    false
}

pub(in crate::tui) fn format_subagent_config_summary(
    config: &SubagentConfig,
    status: Option<&pb::HostStatus>,
) -> String {
    let mut lines = vec!["Subagent config (~/.volvoxcode/settings.json):".to_owned()];
    for mode in SUBAGENT_MODES {
        let route_desc = match config.mode_config(mode).filter(|c| c.has_route()) {
            None => "inherit".to_owned(),
            Some(entry) => {
                let acct_id = entry.account_id.as_deref().unwrap_or("");
                let catalog = status
                    .and_then(|s| s.accounts.iter().find(|a| a.id == acct_id))
                    .and_then(|a| a.catalog.as_ref());
                let mut s = acct_id.to_owned();
                if let Some(m) = &entry.model {
                    s.push('/');
                    s.push_str(resolve_catalog_model_label(catalog, m));
                }
                if let Some(t) = &entry.thinking {
                    s.push_str(&format!(
                        " ({})",
                        resolve_catalog_thinking_label(catalog, t)
                    ));
                }
                s
            }
        };
        let eff = config.resolve_limits(mode);
        lines.push(format!(
            "  {:<8} {:<24} steps:{}  idle:{}  grace:{}  repeat:{}  err:{}",
            mode.as_str(),
            route_desc,
            eff.max_steps,
            format_duration_compact(eff.idle_timeout_secs),
            format_duration_compact(eff.grace_timeout_secs),
            format_limit_u32(eff.stuck_repeat_limit),
            format_limit_u32(eff.stuck_error_limit),
        ));
    }
    let d = &config.defaults;
    lines.push(format!(
        "  defaults: idle={} · grace={} · repeat={} · err={} · retention={} · fallback_to_parent={}",
        format_duration_compact(
            d.idle_timeout_secs
                .unwrap_or(DEFAULT_SUBAGENT_IDLE_TIMEOUT_SECS)
        ),
        format_duration_compact(
            d.grace_timeout_secs
                .unwrap_or(DEFAULT_SUBAGENT_GRACE_TIMEOUT_SECS)
        ),
        format_limit_u32(
            d.stuck_repeat_limit
                .unwrap_or(DEFAULT_SUBAGENT_STUCK_REPEAT_LIMIT)
        ),
        format_limit_u32(
            d.stuck_error_limit
                .unwrap_or(DEFAULT_SUBAGENT_STUCK_ERROR_LIMIT)
        ),
        format_duration_compact(d.retention_secs.unwrap_or(DEFAULT_SUBAGENT_RETENTION_SECS)),
        if config.fallback_to_parent {
            "on"
        } else {
            "off"
        }
    ));
    lines.join("\n")
}

fn cycle_opt_u64(cur: Option<u64>, presets: &[Option<u64>], forward: bool) -> Option<u64> {
    if let Some(idx) = presets.iter().position(|p| *p == cur) {
        let next = if forward {
            (idx + 1) % presets.len()
        } else if idx == 0 {
            presets.len() - 1
        } else {
            idx - 1
        };
        presets[next]
    } else if forward {
        presets.get(1).copied().flatten()
    } else {
        presets.last().copied().flatten()
    }
}

fn cycle_opt_u32(cur: Option<u32>, presets: &[Option<u32>], forward: bool) -> Option<u32> {
    if let Some(idx) = presets.iter().position(|p| *p == cur) {
        let next = if forward {
            (idx + 1) % presets.len()
        } else if idx == 0 {
            presets.len() - 1
        } else {
            idx - 1
        };
        presets[next]
    } else if forward {
        presets.get(1).copied().flatten()
    } else {
        presets.last().copied().flatten()
    }
}

fn apply_patches_to_config(
    config: &mut SubagentConfig,
    target: LimitsTarget,
    patches: &[LimitPatch],
) {
    match target {
        LimitsTarget::Mode(mode) => {
            let mut entry: SubagentModeConfig = config.modes.remove(&mode).unwrap_or_default();
            for p in patches {
                match *p {
                    LimitPatch::MaxSteps(v) => entry.max_steps = v,
                    LimitPatch::IdleTimeout(v) => entry.idle_timeout_secs = v,
                    LimitPatch::GraceTimeout(v) => entry.grace_timeout_secs = v,
                    LimitPatch::StuckRepeat(v) => entry.stuck_repeat_limit = v,
                    LimitPatch::StuckError(v) => entry.stuck_error_limit = v,
                    LimitPatch::Retention(_) => {}
                }
            }
            config.set_mode_config(mode, Some(entry));
        }
        LimitsTarget::Defaults => {
            let d: &mut SubagentDefaults = &mut config.defaults;
            for p in patches {
                match *p {
                    LimitPatch::IdleTimeout(v) => d.idle_timeout_secs = v,
                    LimitPatch::GraceTimeout(v) => d.grace_timeout_secs = v,
                    LimitPatch::StuckRepeat(v) => d.stuck_repeat_limit = v,
                    LimitPatch::StuckError(v) => d.stuck_error_limit = v,
                    LimitPatch::Retention(v) => d.retention_secs = v,
                    LimitPatch::MaxSteps(_) => {}
                }
            }
            config.defaults = config.defaults.clone().normalized();
        }
    }
}

impl State {
    fn collect_subagent_account_options(&self) -> Vec<SubagentAccountOption> {
        let Some(status) = self.daemon.status.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(status.accounts.len());
        for acct in &status.accounts {
            let is_api = status
                .providers
                .iter()
                .find(|p| p.id == acct.provider)
                .is_some_and(|p| p.transport == pb::ProviderTransport::Api as i32);
            let logged_in =
                acct.state == "ready" || acct.login.as_ref().is_some_and(|l| l.state == "ready");
            let pref = self
                .session
                .preferences
                .as_ref()
                .map(|p| p.model_selection(&acct.id))
                .unwrap_or_default();
            out.push(SubagentAccountOption {
                id: acct.id.clone(),
                provider: acct.provider.clone(),
                label: acct.label.clone(),
                state: acct.state.clone(),
                logged_in,
                is_api,
                credentials_configured: acct.credentials_configured,
                saved_model: pref.model,
                saved_thinking: pref.thinking,
                catalog: acct.catalog.clone(),
            });
        }
        out
    }

    pub(in crate::tui) fn open_subagent_config(&mut self, config: SubagentConfig) {
        let accounts = self.collect_subagent_account_options();
        self.overlay = Some(Overlay::SubagentConfig(Box::new(
            SubagentConfigOverlay::new(config, accounts),
        )));
    }

    pub(in crate::tui) fn apply_subagent_config_mutation(
        &mut self,
        mut config: SubagentConfig,
        mutation: SubagentConfigMutation,
        sink: &mut dyn EffectSink,
    ) {
        let previous = config.clone();
        let summary = match mutation {
            SubagentConfigMutation::SetRoute {
                mode,
                account_id,
                model,
                thinking,
            } => {
                let msg = match account_id.as_deref() {
                    Some(acct) => {
                        let target = match (&model, &thinking) {
                            (Some(m), Some(t)) => format!("{acct}/{m} ({t})"),
                            (Some(m), None) => format!("{acct}/{m}"),
                            (None, Some(t)) => format!("{acct} ({t})"),
                            (None, None) => acct.to_owned(),
                        };
                        format!("Subagent {} route → {target}", mode.as_str())
                    }
                    None => format!("Subagent {} route → inherit", mode.as_str()),
                };
                config.set_mode_route(mode, account_id, model, thinking);
                msg
            }
            SubagentConfigMutation::SetLimits { target, patches } => {
                apply_patches_to_config(&mut config, target, &patches);
                match target {
                    LimitsTarget::Mode(m) => {
                        let eff = config.resolve_limits(m);
                        format!(
                            "Subagent {} limits → steps:{} idle:{} grace:{} repeat:{} err:{}",
                            m.as_str(),
                            eff.max_steps,
                            format_duration_compact(eff.idle_timeout_secs),
                            format_duration_compact(eff.grace_timeout_secs),
                            format_limit_u32(eff.stuck_repeat_limit),
                            format_limit_u32(eff.stuck_error_limit),
                        )
                    }
                    LimitsTarget::Defaults => {
                        let d = &config.defaults;
                        format!(
                            "Subagent defaults → idle:{} grace:{} repeat:{} err:{} retention:{}",
                            format_duration_compact(
                                d.idle_timeout_secs
                                    .unwrap_or(DEFAULT_SUBAGENT_IDLE_TIMEOUT_SECS)
                            ),
                            format_duration_compact(
                                d.grace_timeout_secs
                                    .unwrap_or(DEFAULT_SUBAGENT_GRACE_TIMEOUT_SECS)
                            ),
                            format_limit_u32(
                                d.stuck_repeat_limit
                                    .unwrap_or(DEFAULT_SUBAGENT_STUCK_REPEAT_LIMIT)
                            ),
                            format_limit_u32(
                                d.stuck_error_limit
                                    .unwrap_or(DEFAULT_SUBAGENT_STUCK_ERROR_LIMIT)
                            ),
                            format_duration_compact(
                                d.retention_secs.unwrap_or(DEFAULT_SUBAGENT_RETENTION_SECS)
                            ),
                        )
                    }
                }
            }
            SubagentConfigMutation::Reset(ResetTarget::Mode(mode)) => {
                config.clear_mode(mode);
                format!("Subagent {} reset to defaults", mode.as_str())
            }
            SubagentConfigMutation::Reset(ResetTarget::Defaults) => {
                config.clear_defaults();
                "Subagent global defaults reset".to_owned()
            }
            SubagentConfigMutation::Reset(ResetTarget::All) => {
                config.clear_all();
                "Subagent config reset to defaults (all modes & defaults)".to_owned()
            }
            SubagentConfigMutation::Fallback(enabled) => {
                config.fallback_to_parent = enabled;
                format!(
                    "Subagent fallback_to_parent → {}",
                    if enabled { "on" } else { "off" }
                )
            }
        };
        let proto = config.to_proto();
        self.session.subagent_config_seq = self.session.subagent_config_seq.wrapping_add(1);
        let seq = self.session.subagent_config_seq;
        self.send(
            sink,
            Command::rpc(
                RpcTag::SubagentConfigSave {
                    seq,
                    previous: Box::new(previous),
                    announce: Some(summary),
                },
                RpcRequest::SetSubagentConfig(proto),
            ),
        );
    }

    pub(in crate::tui) fn open_subagent_model_picker(
        &mut self,
        mode: SubagentMode,
        account_id: String,
        catalog: pb::ModelCatalog,
    ) {
        self.daemon.cache_account_catalog(&account_id, &catalog);
        let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() else {
            return;
        };
        modal.loading_models = false;
        if let Some(acct) = modal.accounts.iter_mut().find(|a| a.id == account_id) {
            acct.catalog = Some(catalog.clone());
        }
        let current_entry = modal
            .config
            .mode_config(mode)
            .filter(|e| e.account_id.as_deref() == Some(account_id.as_str()));
        let current_model = current_entry.and_then(|e| e.model.as_deref());
        let current_thinking = current_entry.and_then(|e| e.thinking.as_deref());

        let acct_opt = modal.accounts.iter().find(|a| a.id == account_id);
        let default_label = match acct_opt.and_then(|a| a.saved_model.as_deref()) {
            Some(saved) => format!(
                "Account default ({})",
                resolve_catalog_model_label(Some(&catalog), saved)
            ),
            None => "Account default".to_owned(),
        };

        let mut items = Vec::new();
        let default_is_current = current_entry.is_some() && current_model.is_none();
        let mut default_choice = ModelChoice::new(None, &catalog.thinking, current_thinking)
            .with_current(default_is_current);
        if default_choice.levels.len() == 1 && default_choice.levels[0].id.is_none() {
            default_choice.levels[0].label = "Account default".into();
            default_choice.selected = 0;
        } else {
            default_choice.levels.insert(
                0,
                model_picker::Level {
                    id: None,
                    label: "Account default".into(),
                },
            );
            default_choice.selected = if current_thinking.is_some() {
                default_choice.selected + 1
            } else {
                0
            };
        }
        items.push(ModelPickerItem {
            label: default_label,
            choice: default_choice,
        });
        let mut selected = 0usize;
        for model in catalog.models.iter().filter(|m| !m.locked) {
            let id = model.mode_id.as_str();
            if id.is_empty() {
                continue;
            }
            let is_current = current_model == Some(id);
            if is_current {
                selected = items.len();
            }
            let levels = catalog
                .model_thinking
                .get(id)
                .map(|list| list.options.as_slice())
                .unwrap_or(&[]);
            items.push(ModelPickerItem {
                label: model_picker::title(model),
                choice: ModelChoice::new(Some(id.into()), levels, current_thinking)
                    .with_current(is_current),
            });
        }

        modal.step = SubagentStep::PickModel {
            mode,
            account_id: account_id.clone(),
            picker: ModelPickerOverlay {
                title: format!(
                    "Subagent [{}] {account_id} · ↑↓ model · ←→ thinking · Enter save · Esc back",
                    mode.as_str()
                ),
                items,
                selected,
            },
        };
    }

    fn persist_overlay_subagent_config(
        &mut self,
        previous: SubagentConfig,
        next: SubagentConfig,
        sink: &mut dyn EffectSink,
    ) {
        let proto = next.to_proto();
        self.session.subagent_config_seq = self.session.subagent_config_seq.wrapping_add(1);
        let seq = self.session.subagent_config_seq;
        self.send(
            sink,
            Command::rpc(
                RpcTag::SubagentConfigSave {
                    seq,
                    previous: Box::new(previous),
                    announce: None,
                },
                RpcRequest::SetSubagentConfig(proto),
            ),
        );
    }

    pub(in crate::tui) fn handle_subagent_config_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        let is_typing_limit = matches!(
            self.overlay.as_ref(),
            Some(Overlay::SubagentConfig(m))
                if matches!(m.step, SubagentStep::EditLimits { editing: Some(_), .. })
        );
        if !is_typing_limit {
            if let Some(up) = list_nav_key(&key) {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    modal.move_selection(up);
                }
                return;
            }
        }

        let step_kind = match self.overlay.as_ref() {
            Some(Overlay::SubagentConfig(m)) => match &m.step {
                SubagentStep::Master => 0u8,
                SubagentStep::PickAccount { .. } => 1u8,
                SubagentStep::PickModel { .. } => 2u8,
                SubagentStep::EditLimits { .. } => 3u8,
            },
            _ => return,
        };

        match step_kind {
            0 => self.handle_subagent_master_key(key, ctrl, alt, sink),
            1 => self.handle_subagent_pick_account_key(key, sink),
            2 => self.handle_subagent_pick_model_key(key, ctrl, alt, sink),
            3 => self.handle_subagent_edit_limits_key(key, ctrl, alt, sink),
            _ => {}
        }
    }

    fn handle_subagent_master_key(
        &mut self,
        key: event::KeyEvent,
        ctrl: bool,
        alt: bool,
        sink: &mut dyn EffectSink,
    ) {
        match key.code {
            KeyCode::Esc => {
                self.session.subagent_catalog_seq =
                    self.session.subagent_catalog_seq.wrapping_add(1);
                self.overlay = None;
            }
            KeyCode::Left | KeyCode::Right if !ctrl && !alt => {
                let forward = key.code == KeyCode::Right;
                self.cycle_subagent_account(forward, sink);
            }
            KeyCode::Enter | KeyCode::Char('e') if !ctrl && !alt => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    let mode = modal.selected_mode();
                    let cur_acct = modal
                        .config
                        .mode_config(mode)
                        .and_then(|r| r.account_id.as_deref());
                    let selected = cur_acct
                        .and_then(|id| modal.accounts.iter().position(|a| a.id == id))
                        .map(|idx| idx + 1)
                        .unwrap_or(0);
                    modal.step = SubagentStep::PickAccount { mode, selected };
                }
            }
            KeyCode::Char('l') if !ctrl && !alt => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    let mode = modal.selected_mode();
                    modal.step = SubagentStep::EditLimits {
                        target: LimitsTarget::Mode(mode),
                        selected: 0,
                        editing: None,
                    };
                }
            }
            KeyCode::Char('g') if !ctrl && !alt => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    modal.step = SubagentStep::EditLimits {
                        target: LimitsTarget::Defaults,
                        selected: 0,
                        editing: None,
                    };
                }
            }
            KeyCode::Delete | KeyCode::Backspace | KeyCode::Char('d' | 'x') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    let mode = modal.selected_mode();
                    if modal.config.mode_config(mode).is_some() {
                        let prev = modal.config.clone();
                        modal.config.clear_mode(mode);
                        Some((prev, modal.config.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_config(prev, next, sink);
                }
            }
            KeyCode::Char('R') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if modal.config != SubagentConfig::default() {
                        let prev = modal.config.clone();
                        modal.config.clear_all();
                        Some((prev, modal.config.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_config(prev, next, sink);
                }
            }
            KeyCode::Char('f' | 'F') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    let prev = modal.config.clone();
                    modal.config.fallback_to_parent = !modal.config.fallback_to_parent;
                    Some((prev, modal.config.clone()))
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_config(prev, next, sink);
                }
            }
            _ => {}
        }
    }

    fn cycle_subagent_account(&mut self, forward: bool, sink: &mut dyn EffectSink) {
        let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
            if modal.accounts.is_empty() {
                return;
            }
            let mode = modal.selected_mode();
            let total = modal.accounts.len() + 1; // 0 = inherit, 1..=N = accounts
            let current_idx = modal
                .config
                .mode_config(mode)
                .and_then(|r| r.account_id.as_deref())
                .and_then(|id| modal.accounts.iter().position(|a| a.id == id))
                .map(|i| i + 1)
                .unwrap_or(0);
            let next_idx = if forward {
                (current_idx + 1) % total
            } else if current_idx == 0 {
                total - 1
            } else {
                current_idx - 1
            };
            let prev = modal.config.clone();
            if next_idx == 0 {
                modal.config.set_mode_route(mode, None, None, None);
            } else {
                let acct = &modal.accounts[next_idx - 1];
                modal
                    .config
                    .set_mode_route(mode, Some(acct.id.clone()), None, None);
            }
            Some((prev, modal.config.clone()))
        } else {
            None
        };
        if let Some((prev, next)) = change {
            self.persist_overlay_subagent_config(prev, next, sink);
        }
    }

    fn handle_subagent_pick_account_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        match key.code {
            KeyCode::Esc => {
                self.session.subagent_catalog_seq =
                    self.session.subagent_catalog_seq.wrapping_add(1);
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    modal.loading_models = false;
                    modal.step = SubagentStep::Master;
                }
            }
            KeyCode::Enter => {
                enum Action {
                    SetInherit(SubagentConfig, SubagentConfig),
                    FetchCatalog(SubagentMode, String),
                    AddAccount,
                    None,
                }
                let action = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickAccount { mode, selected } = modal.step {
                        if selected == 0 {
                            let prev = modal.config.clone();
                            modal.config.set_mode_route(mode, None, None, None);
                            modal.step = SubagentStep::Master;
                            Action::SetInherit(prev, modal.config.clone())
                        } else if selected <= modal.accounts.len() {
                            let acct_id = modal.accounts[selected - 1].id.clone();
                            modal.loading_models = true;
                            Action::FetchCatalog(mode, acct_id)
                        } else {
                            Action::AddAccount
                        }
                    } else {
                        Action::None
                    }
                } else {
                    Action::None
                };

                match action {
                    Action::SetInherit(prev, next) => {
                        self.persist_overlay_subagent_config(prev, next, sink);
                    }
                    Action::FetchCatalog(mode, account_id) => {
                        self.session.subagent_catalog_seq =
                            self.session.subagent_catalog_seq.wrapping_add(1);
                        let seq = self.session.subagent_catalog_seq;
                        self.send(
                            sink,
                            Command::rpc(
                                RpcTag::SubagentModelCatalog {
                                    seq,
                                    mode,
                                    account_id: account_id.clone(),
                                },
                                RpcRequest::GetCatalog(pb::AccountRef { account_id }),
                            ),
                        );
                    }
                    Action::AddAccount => {
                        self.open_account_add_provider_picker("");
                    }
                    Action::None => {}
                }
            }
            _ => {}
        }
    }

    fn handle_subagent_pick_model_key(
        &mut self,
        key: event::KeyEvent,
        ctrl: bool,
        alt: bool,
        sink: &mut dyn EffectSink,
    ) {
        match key.code {
            KeyCode::Esc => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel {
                        mode,
                        ref account_id,
                        ..
                    } = modal.step
                    {
                        let selected = modal
                            .accounts
                            .iter()
                            .position(|a| &a.id == account_id)
                            .map(|i| i + 1)
                            .unwrap_or(0);
                        modal.step = SubagentStep::PickAccount { mode, selected };
                    }
                }
            }
            KeyCode::Left | KeyCode::Char('h') if !ctrl && !alt => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel { picker, .. } = &mut modal.step {
                        picker.shift_thinking(false);
                    }
                }
            }
            KeyCode::Right | KeyCode::Char('l') if !ctrl && !alt => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel { picker, .. } = &mut modal.step {
                        picker.shift_thinking(true);
                    }
                }
            }
            KeyCode::Enter => {
                let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel {
                        mode,
                        ref account_id,
                        ref picker,
                    } = modal.step
                    {
                        if let Some(item) = picker.items.get(picker.selected) {
                            let prev = modal.config.clone();
                            modal.config.set_mode_route(
                                mode,
                                Some(account_id.clone()),
                                item.choice.id.clone(),
                                item.choice.level().id.clone(),
                            );
                            modal.step = SubagentStep::Master;
                            Some((prev, modal.config.clone()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_config(prev, next, sink);
                }
            }
            _ => {}
        }
    }

    fn handle_subagent_edit_limits_key(
        &mut self,
        key: event::KeyEvent,
        ctrl: bool,
        alt: bool,
        sink: &mut dyn EffectSink,
    ) {
        const STEPS_PRESETS: &[Option<u32>] = &[
            None,
            Some(10),
            Some(20),
            Some(24),
            Some(30),
            Some(40),
            Some(60),
            Some(100),
        ];
        const IDLE_PRESETS: &[Option<u64>] =
            &[None, Some(300), Some(600), Some(900), Some(1800), Some(0)];
        const GRACE_PRESETS: &[Option<u64>] =
            &[None, Some(30), Some(60), Some(90), Some(180), Some(0)];
        const STUCK_PRESETS: &[Option<u32>] = &[
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(8),
            Some(10),
            Some(0),
        ];
        const RETENTION_PRESETS: &[Option<u64>] =
            &[None, Some(600), Some(1800), Some(3600), Some(7200), Some(0)];

        // Check if currently typing inline text.
        let is_editing = matches!(
            self.overlay.as_ref(),
            Some(Overlay::SubagentConfig(m))
                if matches!(m.step, SubagentStep::EditLimits { editing: Some(_), .. })
        );
        if is_editing {
            match key.code {
                KeyCode::Esc => {
                    if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                        if let SubagentStep::EditLimits { editing, .. } = &mut modal.step {
                            *editing = None;
                        }
                    }
                }
                KeyCode::Backspace => {
                    if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                        if let SubagentStep::EditLimits {
                            editing: Some(buf), ..
                        } = &mut modal.step
                        {
                            buf.pop();
                        }
                    }
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                        if let SubagentStep::EditLimits {
                            editing: Some(buf), ..
                        } = &mut modal.step
                        {
                            if buf.chars().count() < 16 {
                                buf.push(c);
                            }
                        }
                    }
                }
                KeyCode::Enter => {
                    let parsed: Option<Result<(SubagentConfig, SubagentConfig), String>> =
                        if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                            if let SubagentStep::EditLimits {
                                target,
                                selected,
                                editing,
                            } = &mut modal.step
                            {
                                let raw = editing.take().unwrap_or_default();
                                let patch_res = match (*target, *selected) {
                                    (LimitsTarget::Mode(_), 0) => {
                                        parse_u32_override(&raw, false).map(LimitPatch::MaxSteps)
                                    }
                                    (LimitsTarget::Mode(_), 1) | (LimitsTarget::Defaults, 0) => {
                                        parse_duration_override(&raw).map(LimitPatch::IdleTimeout)
                                    }
                                    (LimitsTarget::Mode(_), 2) | (LimitsTarget::Defaults, 1) => {
                                        parse_duration_override(&raw).map(LimitPatch::GraceTimeout)
                                    }
                                    (LimitsTarget::Mode(_), 3) | (LimitsTarget::Defaults, 2) => {
                                        parse_u32_override(&raw, true).map(LimitPatch::StuckRepeat)
                                    }
                                    (LimitsTarget::Mode(_), 4) | (LimitsTarget::Defaults, 3) => {
                                        parse_u32_override(&raw, true).map(LimitPatch::StuckError)
                                    }
                                    (LimitsTarget::Defaults, 4) => {
                                        parse_duration_override(&raw).map(LimitPatch::Retention)
                                    }
                                    _ => Err("unknown field".into()),
                                };
                                Some(patch_res.map(|patch| {
                                    let prev = modal.config.clone();
                                    apply_patches_to_config(&mut modal.config, *target, &[patch]);
                                    (prev, modal.config.clone())
                                }))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                    match parsed {
                        Some(Ok((prev, next))) => {
                            self.persist_overlay_subagent_config(prev, next, sink);
                        }
                        Some(Err(msg)) => {
                            self.error(&format!("Invalid limit value: {msg}"));
                        }
                        None => {}
                    }
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    modal.step = SubagentStep::Master;
                }
            }
            KeyCode::Enter => {
                if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::EditLimits { editing, .. } = &mut modal.step {
                        *editing = Some(String::new());
                    }
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l') if !ctrl && !alt => {
                let forward = matches!(key.code, KeyCode::Right | KeyCode::Char('l'));
                let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::EditLimits {
                        target, selected, ..
                    } = modal.step
                    {
                        let prev = modal.config.clone();
                        let patch = match (target, selected) {
                            (LimitsTarget::Mode(mode), 0) => {
                                let cur = modal.config.mode_config(mode).and_then(|c| c.max_steps);
                                LimitPatch::MaxSteps(cycle_opt_u32(cur, STEPS_PRESETS, forward))
                            }
                            (LimitsTarget::Mode(mode), 1) => {
                                let cur = modal
                                    .config
                                    .mode_config(mode)
                                    .and_then(|c| c.idle_timeout_secs);
                                LimitPatch::IdleTimeout(cycle_opt_u64(cur, IDLE_PRESETS, forward))
                            }
                            (LimitsTarget::Mode(mode), 2) => {
                                let cur = modal
                                    .config
                                    .mode_config(mode)
                                    .and_then(|c| c.grace_timeout_secs);
                                LimitPatch::GraceTimeout(cycle_opt_u64(cur, GRACE_PRESETS, forward))
                            }
                            (LimitsTarget::Mode(mode), 3) => {
                                let cur = modal
                                    .config
                                    .mode_config(mode)
                                    .and_then(|c| c.stuck_repeat_limit);
                                LimitPatch::StuckRepeat(cycle_opt_u32(cur, STUCK_PRESETS, forward))
                            }
                            (LimitsTarget::Mode(mode), 4) => {
                                let cur = modal
                                    .config
                                    .mode_config(mode)
                                    .and_then(|c| c.stuck_error_limit);
                                LimitPatch::StuckError(cycle_opt_u32(cur, STUCK_PRESETS, forward))
                            }
                            (LimitsTarget::Defaults, 0) => {
                                let cur = modal.config.defaults.idle_timeout_secs;
                                LimitPatch::IdleTimeout(cycle_opt_u64(cur, IDLE_PRESETS, forward))
                            }
                            (LimitsTarget::Defaults, 1) => {
                                let cur = modal.config.defaults.grace_timeout_secs;
                                LimitPatch::GraceTimeout(cycle_opt_u64(cur, GRACE_PRESETS, forward))
                            }
                            (LimitsTarget::Defaults, 2) => {
                                let cur = modal.config.defaults.stuck_repeat_limit;
                                LimitPatch::StuckRepeat(cycle_opt_u32(cur, STUCK_PRESETS, forward))
                            }
                            (LimitsTarget::Defaults, 3) => {
                                let cur = modal.config.defaults.stuck_error_limit;
                                LimitPatch::StuckError(cycle_opt_u32(cur, STUCK_PRESETS, forward))
                            }
                            (LimitsTarget::Defaults, 4) => {
                                let cur = modal.config.defaults.retention_secs;
                                LimitPatch::Retention(cycle_opt_u64(
                                    cur,
                                    RETENTION_PRESETS,
                                    forward,
                                ))
                            }
                            _ => return,
                        };
                        apply_patches_to_config(&mut modal.config, target, &[patch]);
                        Some((prev, modal.config.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_config(prev, next, sink);
                }
            }
            KeyCode::Delete | KeyCode::Backspace | KeyCode::Char('d') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentConfig(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::EditLimits {
                        target, selected, ..
                    } = modal.step
                    {
                        let prev = modal.config.clone();
                        let patch = match (target, selected) {
                            (LimitsTarget::Mode(_), 0) => LimitPatch::MaxSteps(None),
                            (LimitsTarget::Mode(_), 1) | (LimitsTarget::Defaults, 0) => {
                                LimitPatch::IdleTimeout(None)
                            }
                            (LimitsTarget::Mode(_), 2) | (LimitsTarget::Defaults, 1) => {
                                LimitPatch::GraceTimeout(None)
                            }
                            (LimitsTarget::Mode(_), 3) | (LimitsTarget::Defaults, 2) => {
                                LimitPatch::StuckRepeat(None)
                            }
                            (LimitsTarget::Mode(_), 4) | (LimitsTarget::Defaults, 3) => {
                                LimitPatch::StuckError(None)
                            }
                            (LimitsTarget::Defaults, 4) => LimitPatch::Retention(None),
                            _ => return,
                        };
                        apply_patches_to_config(&mut modal.config, target, &[patch]);
                        if modal.config != prev {
                            Some((prev, modal.config.clone()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_config(prev, next, sink);
                }
            }
            _ => {}
        }
    }
}
