//! Tool Inspector configuration (`/inspector`), interactive live-preview modal,
//! and fullscreen Inspector zoom overlay key handling.
use super::CommandSpec;
use crate::tui::{
    canvas::Canvas,
    hit_map::HitMap,
    layout::{
        AfterTurnPolicy, InspectorConfig, InspectorMode, Placement, Rect, INSPECTOR_MAX_WIDTH_PCT,
        INSPECTOR_MIN_WIDTH_PCT,
    },
    markdown::Face,
    reducer::{EffectSink, State},
    theme::Theme,
    ui::{
        overlay::Overlay,
        simple_menu::{list_nav_key, move_index, render_simple_list, simple_list_placement},
    },
};
use crossterm::event::{self, KeyCode};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/inspector",
    aliases: &[],
    summary: "Configure Tool Inspector layout (inline|side|off, width, after-turn, follow)",
    subcommands: &[
        "inline", "side", "off", "fit", "collapse", "keep", "follow", "manual",
    ],
    run: run_inspector,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum InspectorField {
    Mode,
    Width,
    AfterTurn,
    Follow,
}

const FIELDS: [InspectorField; 4] = [
    InspectorField::Mode,
    InspectorField::Width,
    InspectorField::AfterTurn,
    InspectorField::Follow,
];

pub(in crate::tui) struct InspectorOverlay {
    pub config: InspectorConfig,
    pub origin: InspectorConfig,
    pub selected: usize,
}

impl InspectorOverlay {
    pub(in crate::tui) fn new(
        config: InspectorConfig,
        origin: InspectorConfig,
        selected: usize,
    ) -> Self {
        Self {
            config: config.normalized(),
            origin,
            selected: selected.min(FIELDS.len() - 1),
        }
    }

    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        move_index(&mut self.selected, FIELDS.len(), up);
    }

    pub(in crate::tui) fn shift(&mut self, forward: bool) -> InspectorConfig {
        let field = FIELDS[self.selected];
        match field {
            InspectorField::Mode => self.config.mode = self.config.mode.cycle(forward),
            InspectorField::Width => {
                self.config.width_pct = if forward {
                    self.config
                        .width_pct
                        .saturating_add(5)
                        .min(INSPECTOR_MAX_WIDTH_PCT)
                } else {
                    self.config
                        .width_pct
                        .saturating_sub(5)
                        .max(INSPECTOR_MIN_WIDTH_PCT)
                };
            }
            InspectorField::AfterTurn => {
                self.config.after_turn = self.config.after_turn.cycle(forward);
            }
            InspectorField::Follow => self.config.follow = !self.config.follow,
        }
        self.config = self.config.normalized();
        self.config
    }

    pub(in crate::tui) fn row_labels(&self) -> Vec<String> {
        let cfg = self.config;
        vec![
            format!("Mode         ‹ {} ›", cfg.mode.label()),
            format!("Width        ‹ {}% ›", cfg.width_pct),
            format!("After-turn   ‹ {} ›", cfg.after_turn.label()),
            format!(
                "Auto-follow  ‹ {} ›",
                if cfg.follow { "Follow" } else { "Manual" }
            ),
        ]
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        simple_list_placement(FIELDS.len())
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        let owned = self.row_labels();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        render_simple_list(
            "Inspector · ↑↓ move · ←→/Space change · Enter save · Esc cancel",
            false,
            &refs,
            self.selected,
            canvas,
            rect,
            hit_map,
            theme,
        )
    }
}

fn run_inspector(state: &mut State, arg: &str, _sink: &mut dyn EffectSink) -> bool {
    if arg.is_empty() {
        let cfg = state.layout.inspector;
        state.open_inspector_menu(cfg, 0);
    } else {
        let mut cfg = state.layout.inspector;
        let mut valid = true;
        let mut explicit_follow = false;
        for token in arg.split_whitespace() {
            match token.to_ascii_lowercase().as_str() {
                "inline" => cfg.mode = InspectorMode::Inline,
                "side" => cfg.mode = InspectorMode::Side,
                "off" => cfg.mode = InspectorMode::Off,
                "fit" => cfg.after_turn = AfterTurnPolicy::Fit,
                "collapse" => cfg.after_turn = AfterTurnPolicy::Collapse,
                "keep" => cfg.after_turn = AfterTurnPolicy::Keep,
                "follow" | "auto" => {
                    cfg.follow = true;
                    explicit_follow = true;
                }
                "manual" => {
                    cfg.follow = false;
                    explicit_follow = true;
                }
                other => {
                    if let Ok(pct) = other.trim_end_matches('%').parse::<u8>() {
                        if (INSPECTOR_MIN_WIDTH_PCT..=INSPECTOR_MAX_WIDTH_PCT).contains(&pct) {
                            cfg.width_pct = pct;
                        } else {
                            valid = false;
                            break;
                        }
                    } else {
                        valid = false;
                        break;
                    }
                }
            }
        }
        if valid {
            state.apply_inspector_config(cfg, true);
            if explicit_follow {
                state.tool_blocks.apply_follow_default(cfg.follow);
            }
        } else {
            state.log(
                "Usage: /inspector [inline|side|off | 35..=70 | fit|collapse|keep | follow|manual]",
            );
        }
    }
    false
}

impl State {
    pub(in crate::tui) fn open_inspector_menu(&mut self, config: InspectorConfig, selected: usize) {
        let origin = match self.overlay.as_ref() {
            Some(Overlay::Inspector(existing)) => existing.origin,
            _ => self.layout.inspector,
        };
        self.overlay = Some(Overlay::Inspector(InspectorOverlay::new(
            config, origin, selected,
        )));
    }

    pub(in crate::tui) fn handle_inspector_menu_key(&mut self, key: event::KeyEvent) {
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Inspector(modal)) = self.overlay.as_mut() {
                modal.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(Overlay::Inspector(modal)) = self.overlay.take() {
                    self.layout.inspector = modal.origin;
                    self.tool_blocks
                        .apply_after_turn_policy(modal.origin.after_turn);
                    self.tool_blocks.bump_layout_rev();
                }
            }
            KeyCode::Char(' ')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                self.shift_inspector_menu_item(true);
            }
            KeyCode::Left | KeyCode::Right => {
                self.shift_inspector_menu_item(key.code == KeyCode::Right);
            }
            KeyCode::Char('h' | 'l')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                self.shift_inspector_menu_item(key.code == KeyCode::Char('l'));
            }
            KeyCode::Enter => {
                if let Some(Overlay::Inspector(modal)) = self.overlay.take() {
                    self.apply_inspector_config(modal.config, true);
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn shift_inspector_menu_item(&mut self, forward: bool) -> bool {
        let Some(Overlay::Inspector(modal)) = self.overlay.as_mut() else {
            return false;
        };
        let cfg = modal.shift(forward);
        self.layout.inspector = cfg;
        self.tool_blocks.apply_after_turn_policy(cfg.after_turn);
        self.tool_blocks.bump_layout_rev();
        true
    }

    pub(in crate::tui) fn apply_inspector_config(
        &mut self,
        config: InspectorConfig,
        announce: bool,
    ) {
        let prev = self.layout.inspector;
        let cfg = config.normalized();
        self.layout.inspector = cfg;
        if cfg.mode != InspectorMode::Off {
            self.inspector_last_active_mode = cfg.mode;
        }
        if cfg.after_turn != prev.after_turn {
            self.tool_blocks.apply_after_turn_policy(cfg.after_turn);
        }
        if cfg.follow != prev.follow {
            self.tool_blocks.apply_follow_default(cfg.follow);
        }
        self.tool_blocks.bump_layout_rev();
        if let Some(data) = &self.session.preferences {
            if let Err(e) = data.set_inspector_config(&cfg) {
                self.log_error(&format!("Inspector setting could not be saved: {e}"));
            }
        }
        if announce {
            let summary = cfg.summary();
            let plain = format!("Inspector: {summary}");
            self.log_spans(
                &plain,
                vec![
                    ("· ".into(), Face::ACCENT),
                    ("Inspector: ".into(), Face::MUTED),
                    (summary, Face::HIGHLIGHT_BOLD),
                ],
            );
        }
    }
}
