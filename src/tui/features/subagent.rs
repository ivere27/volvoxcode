//! Per-mode subagent provider/model routing (`/subagent` / `/sa`) and interactive 4-row matrix overlay.
use super::CommandSpec;
use crate::{
    rpc::{client::RpcRequest, pb},
    store::{SubagentRouteEntry, SubagentRoutesConfig},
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

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/subagent",
    aliases: &["/sa"],
    summary: "Configure per-mode subagent provider/model routing (status|set|unset|fallback)",
    subcommands: &["status", "set", "unset", "clear", "rm", "reset", "fallback"],
    run: run_subagent,
};

pub(in crate::tui) const SUBAGENT_MODES: [SubagentMode; 4] = SubagentMode::ALL;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SubagentRouteMutation {
    Set {
        mode: SubagentMode,
        entry: SubagentRouteEntry,
    },
    Unset {
        mode: Option<SubagentMode>,
    },
    Fallback(bool),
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
}

pub(in crate::tui) struct SubagentRoutesOverlay {
    pub routes: SubagentRoutesConfig,
    pub selected: usize,
    pub accounts: Vec<SubagentAccountOption>,
    pub step: SubagentStep,
    pub loading_models: bool,
}

impl SubagentRoutesOverlay {
    pub(in crate::tui) fn new(
        routes: SubagentRoutesConfig,
        accounts: Vec<SubagentAccountOption>,
    ) -> Self {
        Self {
            routes,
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
        }
    }

    pub(in crate::tui) fn placement(&self, workspace: Rect) -> Placement {
        match &self.step {
            SubagentStep::Master => {
                // title (1) + 4 modes + divider (1) + footer (1) = 7 rows
                Placement::BottomAnchored {
                    max_h: (SUBAGENT_MODES.len() as u16 + 3).min(workspace.h),
                }
            }
            SubagentStep::PickAccount { .. } => simple_list_placement(self.accounts.len() + 2),
            SubagentStep::PickModel { picker, .. } => picker.placement(workspace),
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

    pub(in crate::tui) fn master_row_label_for_width(
        &self,
        mode: SubagentMode,
        avail_w: usize,
    ) -> String {
        let badge = Self::mode_badge(mode);
        let name = format!("{:<7}", mode.as_str());
        let (acct_raw, model_raw, warn) = match self.routes.for_mode(mode) {
            None => (
                "inherit".to_owned(),
                "(follows main session)".to_owned(),
                String::new(),
            ),
            Some(entry) => {
                let acct_opt = self.accounts.iter().find(|a| a.id == entry.account_id);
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
                    .account_warning(&entry.account_id)
                    .map(|w| format!(" {w}"))
                    .unwrap_or_default();
                (entry.account_id.clone(), model_part, warn)
            }
        };
        let fixed_w = 7 + 2 + 2 + 2 + badge.chars().count() + warn.chars().count();
        let flex = avail_w.saturating_sub(fixed_w);
        let acct_w = ((flex * 35) / 100).clamp(8, 16);
        let model_w = flex.saturating_sub(acct_w).max(10);
        let acct_col = format!("{:<width$}", clip(&acct_raw, acct_w), width = acct_w);
        let model_col = format!("{:<width$}", clip(&model_raw, model_w), width = model_w);
        format!("{name}  {acct_col}  {model_col}  {badge}{warn}")
    }

    fn pick_account_rows(&self, mode: SubagentMode) -> Vec<String> {
        let current = self.routes.for_mode(mode).map(|r| r.account_id.as_str());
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
                let title = " Subagent Routing · ↑↓/jk move · Enter/e edit · ←→ cycle account · d/Del reset · R all · f fallback · Esc close";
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
                let foot_y = div_y + 1;
                if foot_y < rect.h {
                    let fb = if self.routes.fallback_to_parent {
                        "[x] on"
                    } else {
                        "[ ] off"
                    };
                    let suffix = if self.loading_models {
                        "Loading model catalog…"
                    } else {
                        "Saved to ~/.volvoxcode/settings.json"
                    };
                    let footer =
                        format!(" Fallback to parent on error: {fb} (f to toggle)   ·   {suffix}");
                    canvas.draw_str(
                        0,
                        foot_y,
                        &clip(&footer, w),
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
        }
    }
}

fn parse_mode(raw: &str) -> Option<SubagentMode> {
    SubagentMode::parse(raw)
}

fn run_subagent(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        state.send(
            sink,
            Command::rpc(
                RpcTag::SubagentRoutesOpen,
                RpcRequest::GetSubagentRoutes(pb::Empty {}),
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
                    RpcTag::SubagentRoutesStatus,
                    RpcRequest::GetSubagentRoutes(pb::Empty {}),
                ),
            );
        }
        "set" => {
            if parts.len() < 3 {
                state.log(
                    "Usage: /subagent set <explore|review|verify|edit> <account_id> [model] [thinking]",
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
                        RpcTag::SubagentRoutesMutate(SubagentRouteMutation::Unset {
                            mode: Some(mode),
                        }),
                        RpcRequest::GetSubagentRoutes(pb::Empty {}),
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
                    RpcTag::SubagentRoutesMutate(SubagentRouteMutation::Set {
                        mode,
                        entry: SubagentRouteEntry {
                            account_id: account_id.to_owned(),
                            model,
                            thinking,
                        },
                    }),
                    RpcRequest::GetSubagentRoutes(pb::Empty {}),
                ),
            );
        }
        "unset" | "clear" | "rm" | "reset" => {
            if parts.len() < 2 {
                state.log("Usage: /subagent unset <explore|review|verify|edit|all>");
                return false;
            }
            let target = parts[1].trim();
            let mode = if target.eq_ignore_ascii_case("all") {
                None
            } else {
                match parse_mode(target) {
                    Some(m) => Some(m),
                    None => {
                        state.error(&format!(
                            "Unknown subagent mode '{}'. Expected: explore, review, verify, edit, or all.",
                            target
                        ));
                        return false;
                    }
                }
            };
            state.send(
                sink,
                Command::rpc(
                    RpcTag::SubagentRoutesMutate(SubagentRouteMutation::Unset { mode }),
                    RpcRequest::GetSubagentRoutes(pb::Empty {}),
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
                    RpcTag::SubagentRoutesMutate(SubagentRouteMutation::Fallback(enabled)),
                    RpcRequest::GetSubagentRoutes(pb::Empty {}),
                ),
            );
        }
        other => {
            state.error(&format!(
                "Unknown /subagent subcommand '{other}'. Use: /subagent [status|set|unset|fallback]"
            ));
        }
    }
    false
}

pub(in crate::tui) fn format_subagent_routes_summary(
    routes: &SubagentRoutesConfig,
    status: Option<&pb::HostStatus>,
) -> String {
    let mut lines = vec!["Subagent routing (~/.volvoxcode/settings.json):".to_owned()];
    for mode in SUBAGENT_MODES {
        let desc = match routes.for_mode(mode) {
            None => "inherit (follows main session)".to_owned(),
            Some(entry) => {
                let catalog = status
                    .and_then(|s| s.accounts.iter().find(|a| a.id == entry.account_id))
                    .and_then(|a| a.catalog.as_ref());
                let mut s = entry.account_id.clone();
                if let Some(m) = &entry.model {
                    s.push('/');
                    s.push_str(resolve_catalog_model_label(catalog, m));
                }
                if let Some(t) = &entry.thinking {
                    s.push_str(&format!(
                        " (thinking: {})",
                        resolve_catalog_thinking_label(catalog, t)
                    ));
                }
                s
            }
        };
        lines.push(format!("  {:<8} {}", mode.as_str(), desc));
    }
    lines.push(format!(
        "  fallback_to_parent: {}",
        if routes.fallback_to_parent {
            "on"
        } else {
            "off"
        }
    ));
    lines.join("\n")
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

    pub(in crate::tui) fn open_subagent_routes(&mut self, routes: SubagentRoutesConfig) {
        let accounts = self.collect_subagent_account_options();
        self.overlay = Some(Overlay::SubagentRoutes(Box::new(
            SubagentRoutesOverlay::new(routes, accounts),
        )));
    }

    pub(in crate::tui) fn apply_subagent_route_mutation(
        &mut self,
        mut routes: SubagentRoutesConfig,
        mutation: SubagentRouteMutation,
        sink: &mut dyn EffectSink,
    ) {
        let previous = routes.clone();
        let summary = match mutation {
            SubagentRouteMutation::Set { mode, entry } => {
                let target = match (&entry.model, &entry.thinking) {
                    (Some(m), Some(t)) => format!("{}/{m} ({t})", entry.account_id),
                    (Some(m), None) => format!("{}/{m}", entry.account_id),
                    (None, Some(t)) => format!("{} ({t})", entry.account_id),
                    (None, None) => entry.account_id.clone(),
                };
                routes.set_mode(mode, Some(entry));
                format!("Subagent {} → {target}", mode.as_str())
            }
            SubagentRouteMutation::Unset { mode: Some(mode) } => {
                routes.set_mode(mode, None);
                format!("Subagent {} → inherit", mode.as_str())
            }
            SubagentRouteMutation::Unset { mode: None } => {
                routes.clear_all();
                "Subagent routes reset to inherit (all modes)".to_owned()
            }
            SubagentRouteMutation::Fallback(enabled) => {
                routes.fallback_to_parent = enabled;
                format!(
                    "Subagent fallback_to_parent → {}",
                    if enabled { "on" } else { "off" }
                )
            }
        };
        let proto = routes.to_proto();
        self.session.subagent_routes_seq = self.session.subagent_routes_seq.wrapping_add(1);
        let seq = self.session.subagent_routes_seq;
        self.send(
            sink,
            Command::rpc(
                RpcTag::SubagentRoutesSave {
                    seq,
                    previous: Box::new(previous),
                    announce: Some(summary),
                },
                RpcRequest::SetSubagentRoutes(proto),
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
        let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() else {
            return;
        };
        modal.loading_models = false;
        if let Some(acct) = modal.accounts.iter_mut().find(|a| a.id == account_id) {
            acct.catalog = Some(catalog.clone());
        }
        let current_entry = modal
            .routes
            .for_mode(mode)
            .filter(|e| e.account_id == account_id);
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

    fn persist_overlay_subagent_routes(
        &mut self,
        previous: SubagentRoutesConfig,
        next: SubagentRoutesConfig,
        sink: &mut dyn EffectSink,
    ) {
        let proto = next.to_proto();
        self.session.subagent_routes_seq = self.session.subagent_routes_seq.wrapping_add(1);
        let seq = self.session.subagent_routes_seq;
        self.send(
            sink,
            Command::rpc(
                RpcTag::SubagentRoutesSave {
                    seq,
                    previous: Box::new(previous),
                    announce: None,
                },
                RpcRequest::SetSubagentRoutes(proto),
            ),
        );
    }

    pub(in crate::tui) fn handle_subagent_routes_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                modal.move_selection(up);
            }
            return;
        }

        let step_kind = match self.overlay.as_ref() {
            Some(Overlay::SubagentRoutes(m)) => match &m.step {
                SubagentStep::Master => 0u8,
                SubagentStep::PickAccount { .. } => 1u8,
                SubagentStep::PickModel { .. } => 2u8,
            },
            _ => return,
        };

        match step_kind {
            0 => self.handle_subagent_master_key(key, ctrl, alt, sink),
            1 => self.handle_subagent_pick_account_key(key, sink),
            2 => self.handle_subagent_pick_model_key(key, ctrl, alt, sink),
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
            KeyCode::Char('h' | 'l') if !ctrl && !alt => {
                let forward = key.code == KeyCode::Char('l');
                self.cycle_subagent_account(forward, sink);
            }
            KeyCode::Enter | KeyCode::Char('e') if !ctrl && !alt => {
                if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    let mode = modal.selected_mode();
                    let cur_acct = modal.routes.for_mode(mode).map(|r| r.account_id.as_str());
                    let selected = cur_acct
                        .and_then(|id| modal.accounts.iter().position(|a| a.id == id))
                        .map(|idx| idx + 1)
                        .unwrap_or(0);
                    modal.step = SubagentStep::PickAccount { mode, selected };
                }
            }
            KeyCode::Delete | KeyCode::Backspace | KeyCode::Char('d' | 'x') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    let mode = modal.selected_mode();
                    if modal.routes.for_mode(mode).is_some() {
                        let prev = modal.routes.clone();
                        modal.routes.set_mode(mode, None);
                        Some((prev, modal.routes.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_routes(prev, next, sink);
                }
            }
            KeyCode::Char('R') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    if !modal.routes.routes.is_empty() {
                        let prev = modal.routes.clone();
                        modal.routes.clear_all();
                        Some((prev, modal.routes.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_routes(prev, next, sink);
                }
            }
            KeyCode::Char('f' | 'F') if !ctrl && !alt => {
                let change = if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    let prev = modal.routes.clone();
                    modal.routes.fallback_to_parent = !modal.routes.fallback_to_parent;
                    Some((prev, modal.routes.clone()))
                } else {
                    None
                };
                if let Some((prev, next)) = change {
                    self.persist_overlay_subagent_routes(prev, next, sink);
                }
            }
            _ => {}
        }
    }

    fn cycle_subagent_account(&mut self, forward: bool, sink: &mut dyn EffectSink) {
        let change = if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
            if modal.accounts.is_empty() {
                return;
            }
            let mode = modal.selected_mode();
            let total = modal.accounts.len() + 1; // 0 = inherit, 1..=N = accounts
            let current_idx = modal
                .routes
                .for_mode(mode)
                .and_then(|r| modal.accounts.iter().position(|a| a.id == r.account_id))
                .map(|i| i + 1)
                .unwrap_or(0);
            let next_idx = if forward {
                (current_idx + 1) % total
            } else if current_idx == 0 {
                total - 1
            } else {
                current_idx - 1
            };
            let prev = modal.routes.clone();
            if next_idx == 0 {
                modal.routes.set_mode(mode, None);
            } else {
                let acct = &modal.accounts[next_idx - 1];
                modal.routes.set_mode(
                    mode,
                    Some(SubagentRouteEntry {
                        account_id: acct.id.clone(),
                        model: None,
                        thinking: None,
                    }),
                );
            }
            Some((prev, modal.routes.clone()))
        } else {
            None
        };
        if let Some((prev, next)) = change {
            self.persist_overlay_subagent_routes(prev, next, sink);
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
                if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    modal.loading_models = false;
                    modal.step = SubagentStep::Master;
                }
            }
            KeyCode::Enter => {
                enum Action {
                    SetInherit(SubagentRoutesConfig, SubagentRoutesConfig),
                    FetchCatalog(SubagentMode, String),
                    AddAccount,
                    None,
                }
                let action = if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickAccount { mode, selected } = modal.step {
                        if selected == 0 {
                            let prev = modal.routes.clone();
                            modal.routes.set_mode(mode, None);
                            modal.step = SubagentStep::Master;
                            Action::SetInherit(prev, modal.routes.clone())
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
                        self.persist_overlay_subagent_routes(prev, next, sink);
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
                if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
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
                if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel { picker, .. } = &mut modal.step {
                        picker.shift_thinking(false);
                    }
                }
            }
            KeyCode::Right | KeyCode::Char('l') if !ctrl && !alt => {
                if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel { picker, .. } = &mut modal.step {
                        picker.shift_thinking(true);
                    }
                }
            }
            KeyCode::Enter => {
                let change = if let Some(Overlay::SubagentRoutes(modal)) = self.overlay.as_mut() {
                    if let SubagentStep::PickModel {
                        mode,
                        ref account_id,
                        ref picker,
                    } = modal.step
                    {
                        if let Some(item) = picker.items.get(picker.selected) {
                            let prev = modal.routes.clone();
                            let entry = SubagentRouteEntry {
                                account_id: account_id.clone(),
                                model: item.choice.id.clone(),
                                thinking: item.choice.level().id.clone(),
                            };
                            modal.routes.set_mode(mode, Some(entry));
                            modal.step = SubagentStep::Master;
                            Some((prev, modal.routes.clone()))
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
                    self.persist_overlay_subagent_routes(prev, next, sink);
                }
            }
            _ => {}
        }
    }
}
