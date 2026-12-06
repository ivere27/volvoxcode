//! Model and thinking-level picker (`/model`), slider rendering, and model preference persistence.
use super::CommandSpec;
use crate::{
    domain::{Result, ServiceError},
    rpc::{client::RpcRequest, pb},
    tui::{
        layout::FrameLayout,
        markdown::{self, Face, Span},
        model_picker::{self, ModelChoice},
        reducer::{Activity, EffectSink, State},
        theme::Theme,
        transcript::clip,
        ui::{
            overlay::Overlay,
            simple_menu::{list_nav_key, move_index},
        },
        worker::{Command, RefreshKind, RpcTag},
    },
};
use crossterm::{
    cursor,
    event::{self, KeyCode},
    queue,
    style::{self, Stylize},
    terminal::{self, ClearType},
};
use std::io::Write;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/model",
    aliases: &[],
    summary: "Choose the model for the next turn",
    subcommands: &["refresh", "default"],
    run: run_model,
};

pub(in crate::tui) struct ModelPickerItem {
    pub label: String,
    pub choice: ModelChoice,
}

pub(in crate::tui) struct ModelPickerOverlay {
    pub title: String,
    pub items: Vec<ModelPickerItem>,
    pub selected: usize,
}

impl ModelPickerOverlay {
    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        move_index(&mut self.selected, self.items.len(), up);
    }

    pub(in crate::tui) fn shift_thinking(&mut self, forward: bool) {
        if let Some(item) = self.items.get_mut(self.selected) {
            item.choice.shift(forward);
        }
    }

    pub(in crate::tui) fn render(
        &self,
        out: &mut impl Write,
        layout: FrameLayout,
        theme: &Theme,
    ) -> Result<()> {
        let w = usize::from(layout.width);
        let anchor = layout.transcript.end();
        let top_bound = layout.transcript.start + u16::from(layout.header.len > 0);
        let avail_total = usize::from(anchor.saturating_sub(top_bound));
        if avail_total.min(8) == 0 {
            return Ok(());
        }
        let selected_model = self.items.get(self.selected).map(|i| &i.choice);
        let allow_two_rows = avail_total >= 5;
        let thinking_rows = selected_model
            .map(|m| model_thinking_rows(m, w, allow_two_rows))
            .unwrap_or_default();
        let has_divider = !thinking_rows.is_empty() && avail_total >= thinking_rows.len() + 3;
        let footer_rows = usize::from(has_divider) + thinking_rows.len();
        let list_cap = avail_total.saturating_sub(1 + footer_rows).clamp(1, 8);
        let visible_count = self.items.len().min(list_cap);
        let start = self
            .selected
            .saturating_sub(visible_count.saturating_sub(1));
        let total_height = 1 + visible_count + footer_rows;
        let top = anchor.saturating_sub(total_height as u16);

        queue!(
            out,
            cursor::MoveTo(0, top),
            style::SetBackgroundColor(theme.background),
            terminal::Clear(ClearType::CurrentLine),
            style::Print(clip(&format!(" {}", self.title), w).with(theme.accent))
        )
        .map_err(ServiceError::storage)?;

        for (i, item) in self
            .items
            .iter()
            .skip(start)
            .take(visible_count)
            .enumerate()
        {
            let y = top + 1 + i as u16;
            let is_selected = start + i == self.selected;
            let is_current = item.choice.is_current;
            let marker = if is_selected { "›" } else { " " };
            let label_text = if is_current {
                format!(" {marker} {}  (current)", item.label)
            } else {
                format!(" {marker} {}", item.label)
            };
            let text = clip(&label_text, w);
            queue!(
                out,
                cursor::MoveTo(0, y),
                style::SetBackgroundColor(theme.background),
                terminal::Clear(ClearType::CurrentLine),
                style::Print(if is_selected {
                    text.with(theme.selected_text).on(theme.selected_background)
                } else if is_current {
                    text.with(theme.accent).on(theme.background)
                } else {
                    text.with(theme.text).on(theme.background)
                })
            )
            .map_err(ServiceError::storage)?;
        }

        let mut footer_y = top + 1 + visible_count as u16;
        if has_divider {
            queue!(
                out,
                cursor::MoveTo(0, footer_y),
                style::SetBackgroundColor(theme.background),
                terminal::Clear(ClearType::CurrentLine)
            )
            .map_err(ServiceError::storage)?;
            footer_y += 1;
        }
        for row_line in &thinking_rows {
            let rendered_w: usize = row_line.iter().map(|s| s.text.width()).sum();
            queue!(out, cursor::MoveTo(0, footer_y)).map_err(ServiceError::storage)?;
            markdown::write_line(out, row_line, theme).map_err(ServiceError::storage)?;
            let safe_w = State::safe_row_width(footer_y, layout.width, layout.height);
            if safe_w > rendered_w {
                queue!(
                    out,
                    style::Print(
                        " ".repeat(safe_w - rendered_w)
                            .with(theme.muted)
                            .on(theme.background)
                    )
                )
                .map_err(ServiceError::storage)?;
            }
            queue!(
                out,
                style::SetBackgroundColor(theme.background),
                terminal::Clear(ClearType::UntilNewLine)
            )
            .map_err(ServiceError::storage)?;
            footer_y += 1;
        }
        Ok(())
    }
}

fn clip_span_pairs(parts: Vec<(String, Face)>, max_width: usize) -> Vec<(String, Face)> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for (text, face) in parts {
        let mut kept = String::new();
        for ch in markdown::strip_controls(&text, false) {
            let w = ch.width().unwrap_or(0);
            if used + w > max_width {
                break;
            }
            used += w;
            kept.push(ch);
        }
        if !kept.is_empty() {
            out.push((kept, face));
        }
        if used >= max_width {
            break;
        }
    }
    out
}

fn model_thinking_rows(
    model: &ModelChoice,
    width: usize,
    allow_two_rows: bool,
) -> Vec<markdown::Line> {
    let n = model.levels.len();
    if n == 0 || width == 0 {
        return Vec::new();
    }
    let selected = model.selected.min(n - 1);
    if n == 1 {
        let level = &model.levels[0];
        let mut parts: Vec<(String, Face)> = vec![("  Thinking  ".into(), Face::MUTED)];
        if level.id.is_none() {
            parts.push((level.label.clone(), Face::MUTED));
        } else {
            parts.push(("◉ ".into(), Face::HIGHLIGHT_BOLD));
            parts.push((level.label.clone(), Face::HIGHLIGHT_BOLD));
            parts.push(("  (only option)".into(), Face::MUTED));
        }
        let clipped = clip_span_pairs(parts, width);
        return vec![clipped
            .into_iter()
            .map(|(text, face)| Span { text, face })
            .collect()];
    }

    let left_arrow_face = if selected > 0 {
        Face::ACCENT
    } else {
        Face::SUBTLE
    };
    let right_arrow_face = if selected + 1 < n {
        Face::ACCENT
    } else {
        Face::SUBTLE
    };

    if allow_two_rows {
        let prefix_w = 12usize;
        let left_pad = 3usize;
        let right_pad = 3usize;
        let max_label_w = model
            .levels
            .iter()
            .map(|l| l.label.width())
            .max()
            .unwrap_or(1)
            .max(1);
        let min_step = max_label_w + 2;
        let overhead = prefix_w + 1 + left_pad + right_pad + 1;
        let avail_for_track = width.saturating_sub(overhead).min(56);
        let min_needed = (n - 1) * min_step + max_label_w;
        if avail_for_track >= min_needed {
            let step = (avail_for_track.saturating_sub(max_label_w) / (n - 1)).clamp(min_step, 14);
            let first_center = prefix_w + 1 + left_pad + max_label_w / 2;
            let centers: Vec<usize> = (0..n).map(|i| first_center + i * step).collect();
            let last_center = *centers.last().unwrap();
            let right_chevron_col = last_center + (max_label_w - max_label_w / 2) + right_pad;

            let mut track = Vec::new();
            track.push(Span {
                text: "  Thinking  ".into(),
                face: Face::MUTED,
            });
            track.push(Span {
                text: "◂".into(),
                face: left_arrow_face,
            });
            let pre_nodes = first_center.saturating_sub(prefix_w + 1);
            if pre_nodes > 0 {
                track.push(Span {
                    text: " ".repeat(pre_nodes),
                    face: Face::MUTED,
                });
            }
            for i in 0..n {
                let (node, node_face) = if i == selected {
                    ("◉", Face::HIGHLIGHT_BOLD)
                } else if i < selected {
                    ("●", Face::ACCENT)
                } else {
                    ("○", Face::MUTED)
                };
                track.push(Span {
                    text: node.into(),
                    face: node_face,
                });
                if i + 1 < n {
                    let seg_len = step.saturating_sub(1);
                    let (seg_ch, seg_face) = if i < selected {
                        ("━", Face::ACCENT)
                    } else {
                        ("─", Face::SUBTLE)
                    };
                    track.push(Span {
                        text: seg_ch.repeat(seg_len),
                        face: seg_face,
                    });
                }
            }
            let post_nodes = right_chevron_col.saturating_sub(last_center + 1);
            if post_nodes > 0 {
                track.push(Span {
                    text: " ".repeat(post_nodes),
                    face: Face::MUTED,
                });
            }
            if right_chevron_col < width {
                track.push(Span {
                    text: "▸".into(),
                    face: right_arrow_face,
                });
            }

            let mut labels = Vec::new();
            let mut cursor_col = 0usize;
            for (i, level) in model.levels.iter().enumerate() {
                let lw = level.label.width();
                let ideal_start = centers[i].saturating_sub(lw / 2);
                let start = if i == 0 {
                    ideal_start
                } else {
                    ideal_start.max(cursor_col + 1)
                };
                if start >= width {
                    break;
                }
                if start > cursor_col {
                    labels.push(Span {
                        text: " ".repeat(start - cursor_col),
                        face: Face::MUTED,
                    });
                }
                let clipped_label = clip(&level.label, width - start);
                let cw = clipped_label.width();
                labels.push(Span {
                    text: clipped_label,
                    face: if i == selected {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::MUTED
                    },
                });
                cursor_col = start + cw;
            }
            return vec![track, labels];
        }
    }

    let mut parts: Vec<(String, Face)> = vec![
        ("  Thinking  ".into(), Face::MUTED),
        ("◂ ".into(), left_arrow_face),
    ];
    for (i, level) in model.levels.iter().enumerate() {
        if i > 0 {
            parts.push((" · ".into(), Face::SUBTLE));
        }
        if i == selected {
            parts.push((format!("[{}]", level.label), Face::HIGHLIGHT_BOLD));
        } else {
            parts.push((level.label.clone(), Face::MUTED));
        }
    }
    parts.push((" ▸".into(), right_arrow_face));
    let clipped = clip_span_pairs(parts, width);
    vec![clipped
        .into_iter()
        .map(|(text, face)| Span { text, face })
        .collect()]
}

fn run_model(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    if !state.has_provider() {
        state.log_no_provider_guide(false);
    } else if arg.is_empty() || arg == "refresh" {
        let refresh = arg == "refresh";
        if refresh && state.busy() {
            state.log("Finish the current task before refreshing model choices.");
        } else {
            if state.turn.active.is_none() {
                state.activity = Activity::Loading;
            }
            let seq = state.next_refresh_seq(RefreshKind::Models);
            if refresh {
                state.log("Refreshing model choices…");
            }
            let account_id = state.session.options.account.clone();
            let req = if refresh {
                RpcRequest::RefreshCatalog(pb::AccountRef {
                    account_id: account_id.clone(),
                })
            } else {
                RpcRequest::GetCatalog(pb::AccountRef {
                    account_id: account_id.clone(),
                })
            };
            state.send(
                sink,
                Command::rpc_refresh(RpcTag::Models { account_id, seq }, req),
            );
        }
    } else {
        state.session.options.overrides.insert("model".into());
        state.session.options.overrides.insert("thinking".into());
        state.session.options.thinking = None;
        state.session.options.model = if arg == "default" {
            None
        } else {
            Some(arg.into())
        };
        if state.turn.active.is_none() {
            state.turn.active_model = None;
        }
        state.save_model_preference();
        state.log("Model selection saved for the next turn.");
    }
    false
}

impl State {
    pub(in crate::tui) fn open_models(&mut self) {
        let mut items = Vec::new();
        let mut selected = 0;
        let mut matched_current = false;
        for model in self.daemon.catalog.models.iter().filter(|m| !m.locked) {
            let id = model.mode_id.as_str();
            if id.is_empty() {
                continue;
            }
            let is_current = self.session.options.model.as_deref() == Some(id)
                || (self.session.options.model.is_none() && model.selected);
            if is_current {
                selected = items.len();
                matched_current = true;
            }
            let levels = self
                .daemon
                .catalog
                .model_thinking
                .get(id)
                .map(|list| list.options.as_slice())
                .unwrap_or(&[]);
            items.push(ModelPickerItem {
                label: model_picker::title(model),
                choice: ModelChoice::new(
                    Some(id.into()),
                    levels,
                    self.session.options.thinking.as_deref(),
                )
                .with_current(is_current),
            });
        }
        let default_is_current = !matched_current && self.session.options.model.is_none();
        if default_is_current {
            selected = items.len();
        }
        let default_label = if self.is_api_provider(self.provider_id()) {
            match self.provider_default_model(self.provider_id()) {
                Some(model) => format!("Provider default ({model})"),
                None => "Provider default".into(),
            }
        } else {
            "Web default".into()
        };
        items.push(ModelPickerItem {
            label: default_label,
            choice: ModelChoice::new(
                None,
                &self.daemon.catalog.thinking,
                self.session.options.thinking.as_deref(),
            )
            .with_current(default_is_current),
        });
        self.overlay = Some(Overlay::Models(ModelPickerOverlay {
            title: "Model · ↑↓ model · ←→ thinking · Enter apply · Esc cancel".into(),
            items,
            selected,
        }));
    }

    pub(in crate::tui) fn apply_model_choice(&mut self, model: ModelChoice) {
        self.session.options.overrides.insert("model".into());
        self.session.options.overrides.insert("thinking".into());
        self.session.options.thinking = model.level().id.clone();
        self.session.options.model = model.id;
        if self.turn.active.is_none() {
            self.turn.active_model = None;
        }
        self.save_model_preference();
        let model_name = self.model_label().to_owned();
        let thinking_name = self.thinking_label().to_owned();
        let plain = format!("Next turn: {model_name} · thinking {thinking_name}");
        self.log_spans(
            &plain,
            vec![
                ("· ".into(), Face::ACCENT),
                ("Next turn: ".into(), Face::MUTED),
                (model_name, Face::ACCENT_BOLD),
                (" · thinking ".into(), Face::MUTED),
                (thinking_name, Face::HIGHLIGHT_BOLD),
            ],
        );
    }

    pub(in crate::tui) fn handle_models_key(&mut self, key: event::KeyEvent) {
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Models(m)) = self.overlay.as_mut() {
                m.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Left | KeyCode::Right => {
                if let Some(Overlay::Models(m)) = self.overlay.as_mut() {
                    m.shift_thinking(key.code == KeyCode::Right);
                }
            }
            KeyCode::Char('h' | 'l')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                if let Some(Overlay::Models(m)) = self.overlay.as_mut() {
                    m.shift_thinking(key.code == KeyCode::Char('l'));
                }
            }
            KeyCode::Enter => {
                if let Some(Overlay::Models(mut m)) = self.overlay.take() {
                    if !m.items.is_empty() {
                        let idx = m.selected.min(m.items.len() - 1);
                        let chosen = m.items.remove(idx).choice;
                        self.apply_model_choice(chosen);
                    }
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn save_model_preference(&mut self) {
        if let Some(data) = &self.session.preferences {
            if let Err(e) = data.set_model_selection(
                &self.session.options.account,
                self.session.options.model.as_deref(),
                self.session.options.thinking.as_deref(),
            ) {
                self.log(&format!("Model selection could not be saved: {e}"));
            }
        }
    }

    pub(in crate::tui) fn load_model_preference(&mut self) {
        let Some(data) = &self.session.preferences else {
            return;
        };
        let pref = data.model_selection(&self.session.options.account);
        let model_overridden = self.session.options.overrides.contains("model");
        if !model_overridden {
            self.session.options.model = pref.model.clone();
        }
        if !self.session.options.overrides.contains("thinking")
            && (!model_overridden || self.session.options.model == pref.model)
        {
            self.session.options.thinking = pref.thinking;
        }
        if !self.session.options.overrides.contains("temporary") {
            self.session.options.temporary = data.temporary();
        }
        let saved_policy = data.execution_policy();
        if self.session.options.yolo {
            let shell_rules = saved_policy
                .map(|p| p.approval.shell_rules)
                .unwrap_or_else(|| self.session.options.policy.approval.shell_rules.clone());
            let mut yolo = crate::agent::sandbox::ExecutionPolicy::yolo();
            yolo.approval.shell_rules = shell_rules;
            self.session.options.policy = yolo;
            self.session.options.no_shell = false;
        } else if !self.session.options.overrides.contains("policy") {
            if let Some(mut pol) = saved_policy {
                if self.session.options.overrides.contains("no_shell") {
                    pol.set_pack(
                        crate::core::model::PACK_SHELL,
                        !self.session.options.no_shell,
                    );
                }
                self.session.options.no_shell = !pol.has_pack(crate::core::model::PACK_SHELL);
                self.session.options.policy = pol;
            }
        } else if self.session.options.policy.approval.shell_rules.is_empty() {
            if let Some(pol) = saved_policy {
                self.session.options.policy.approval.shell_rules = pol.approval.shell_rules;
            }
        }
    }

    pub(in crate::tui) fn handle_models_refresh(
        &mut self,
        account_id: String,
        seq: u64,
        result: std::result::Result<pb::ModelCatalog, String>,
    ) -> bool {
        let is_current = self
            .active_refresh
            .is_some_and(|(active_seq, _)| active_seq == seq)
            && account_id == self.session.options.account;
        if !is_current {
            if let Ok(catalog) = result {
                self.cache_account_catalog(&account_id, &catalog);
            }
            return false;
        }
        self.active_refresh = None;
        match result {
            Ok(catalog) => {
                self.finish_loading_if_idle();
                self.cache_account_catalog(&account_id, &catalog);
                self.daemon.catalog = catalog;
                if self.daemon.catalog.models.is_empty() {
                    self.log("No cached models. Run /model refresh to update.");
                } else {
                    if self.session.options.resume.is_some() {
                        self.log("If you signed in or changed plan during an active chat, run /new to start a fresh session.");
                    }
                    self.open_models();
                }
            }
            Err(error) => self.error(&error),
        }
        true
    }
}
