//! Terminal color theme picker (`/theme`) with live preview, Esc restore, and wide split preview.
use super::CommandSpec;
use crate::tui::{
    canvas::{Canvas, StyleBits},
    hit_map::HitMap,
    layout::{Placement, Rect},
    markdown::{self, Face},
    reducer::{EffectSink, State},
    theme::{self, Theme},
    transcript::clip,
    ui::{
        overlay::Overlay,
        simple_menu::{list_nav_key, move_index, render_simple_list, simple_list_placement},
    },
};
use crossterm::event::{self, KeyCode};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/theme",
    aliases: &[],
    summary: "Choose a terminal color palette",
    subcommands: &["reload"],
    run: run_theme,
};

pub(in crate::tui) struct ThemePickerOverlay {
    pub themes: Vec<Theme>,
    pub selected: usize,
    pub origin: Theme,
}

impl ThemePickerOverlay {
    pub(in crate::tui) fn move_selection(&mut self, up: bool) -> Option<Theme> {
        if self.themes.is_empty() {
            return None;
        }
        move_index(&mut self.selected, self.themes.len(), up);
        self.themes.get(self.selected).cloned()
    }

    pub(in crate::tui) fn placement(&self, workspace: Rect) -> Placement {
        if workspace.w >= 68 {
            const PREVIEW_ROWS: usize = 7;
            let max = usize::from(workspace.h).min(8);
            if max == 0 {
                return Placement::BottomAnchored { max_h: 0 };
            }
            let content_rows = self.themes.len().max(PREVIEW_ROWS).min(max);
            Placement::BottomAnchored {
                max_h: (content_rows + 1) as u16,
            }
        } else {
            simple_list_placement(self.themes.len())
        }
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        active_theme: &Theme,
    ) -> Option<(u16, u16)> {
        if rect.is_empty() {
            return None;
        }
        let w = usize::from(rect.w);
        if w >= 68 {
            let content_rows = usize::from(rect.h.saturating_sub(1)).min(8);
            if content_rows == 0 {
                return None;
            }
            canvas.clear(active_theme.text.into(), active_theme.background.into());
            let start = self.selected.saturating_sub(content_rows.saturating_sub(1));
            let visible: Vec<_> = self.themes.iter().skip(start).take(content_rows).collect();
            let has_footer_hint = visible.len() < content_rows;
            let left_w = (w * 36 / 100).clamp(24, 34);
            let preview_w = w.saturating_sub(left_w + 1);
            let left_w_u16 = left_w as u16;
            let preview_w_u16 = preview_w as u16;

            canvas.draw_vline(
                left_w_u16,
                0,
                rect.h,
                '│',
                active_theme.subtle.into(),
                active_theme.background.into(),
            );

            let header_text = clip(
                if has_footer_hint {
                    " Theme"
                } else {
                    " Theme · ↑↓ · Enter · Esc"
                },
                left_w,
            );
            canvas.draw_str(
                0,
                0,
                &header_text,
                active_theme.accent.into(),
                active_theme.background.into(),
                StyleBits::NONE,
            );
            {
                let mut preview_c = canvas.sub(Rect::new(left_w_u16 + 1, 0, preview_w_u16, 1));
                render_theme_preview_row(active_theme, &mut preview_c, 0, preview_w, true);
            }

            for row_idx in 0..content_rows {
                let y = 1 + row_idx as u16;
                if let Some(theme_item) = visible.get(row_idx) {
                    let selected = start + row_idx == self.selected;
                    let text = clip(
                        &format!(" {} {}", if selected { "›" } else { " " }, theme_item.name),
                        left_w,
                    );
                    let (fg, bg) = if selected {
                        (
                            active_theme.selected_text.into(),
                            active_theme.selected_background.into(),
                        )
                    } else {
                        (active_theme.text.into(), active_theme.background.into())
                    };
                    canvas.fill_rect(Rect::new(0, y, left_w_u16, 1), ' ', fg, bg, StyleBits::NONE);
                    canvas.draw_str(0, y, &text, fg, bg, StyleBits::NONE);
                } else if row_idx + 1 == content_rows {
                    let hint = clip(" Enter select · Esc cancel", left_w);
                    canvas.draw_str(
                        0,
                        y,
                        &hint,
                        active_theme.muted.into(),
                        active_theme.background.into(),
                        StyleBits::NONE,
                    );
                }
                let mut preview_c = canvas.sub(Rect::new(left_w_u16 + 1, y, preview_w_u16, 1));
                render_theme_preview_row(active_theme, &mut preview_c, row_idx, preview_w, false);
            }
            return None;
        }

        let labels: Vec<&str> = self.themes.iter().map(|t| t.name.as_str()).collect();
        render_simple_list(
            "Theme",
            true,
            &labels,
            self.selected,
            canvas,
            rect,
            hit_map,
            active_theme,
        )
    }
}

fn render_theme_preview_row(
    theme: &Theme,
    canvas: &mut Canvas<'_>,
    row: usize,
    width: usize,
    is_header: bool,
) {
    if width == 0 {
        return;
    }
    let id_suffix = format!(" ({})", theme.id);
    let parts: Vec<(&str, Face)> = if is_header {
        vec![
            (" Preview · ", Face::MUTED),
            (theme.name.as_str(), Face::HEADING),
            (&id_suffix, Face::MUTED),
        ]
    } else {
        match row {
            0 => vec![
                (" > ", Face::PROMPT_BOLD),
                ("Summarize active users in ", Face::PROMPT_BOLD),
                ("@[src/users.rs]", Face::CODE_BOLD),
            ],
            1 => vec![
                (" 31   ", Face::MUTED),
                ("fn", Face::syntax(markdown::SyntaxRole::Keyword)),
                (" ", Face::TEXT),
                ("summarize", Face::syntax(markdown::SyntaxRole::Function)),
                ("(users: &[", Face::TEXT),
                ("User", Face::syntax(markdown::SyntaxRole::Type)),
                ("]) -> ", Face::TEXT),
                ("String", Face::syntax(markdown::SyntaxRole::Type)),
                (" {", Face::TEXT),
            ],
            2 => {
                let bg = markdown::DiffBg::Removed;
                vec![
                    (" 32 ", Face::MUTED),
                    ("- ", Face::DANGER_BOLD.with_diff_bg(bg)),
                    (
                        "  ",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "let",
                        Face::syntax(markdown::SyntaxRole::Keyword).with_diff_bg(bg),
                    ),
                    (
                        " active = users.",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "iter",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "().",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "filter",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "(|u| u.",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "ok",
                        Face::syntax(markdown::SyntaxRole::Property).with_diff_bg(bg),
                    ),
                    (
                        ").",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "count",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "();",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                ]
            }
            3 => {
                let bg = markdown::DiffBg::Added;
                vec![
                    (" 32 ", Face::MUTED),
                    ("+ ", Face::HIGHLIGHT_BOLD.with_diff_bg(bg)),
                    (
                        "  ",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "let",
                        Face::syntax(markdown::SyntaxRole::Keyword).with_diff_bg(bg),
                    ),
                    (
                        " n = users.",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "iter",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "().",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "filter",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "(|u| u.",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "is_active()",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        ").",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "count",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "();",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                ]
            }
            4 => vec![
                (" 33     ", Face::MUTED),
                ("let", Face::syntax(markdown::SyntaxRole::Keyword)),
                (" label = ", Face::TEXT),
                ("\"active\"", Face::syntax(markdown::SyntaxRole::String)),
                ("; ", Face::TEXT),
                ("// badge", Face::syntax(markdown::SyntaxRole::Comment)),
            ],
            5 => {
                let bg = markdown::DiffBg::Added;
                vec![
                    (" 34 ", Face::MUTED),
                    ("+ ", Face::HIGHLIGHT_BOLD.with_diff_bg(bg)),
                    (
                        "  ",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "format!",
                        Face::syntax(markdown::SyntaxRole::Macro).with_diff_bg(bg),
                    ),
                    (
                        "(",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "\"{n} {label}: {}\"",
                        Face::syntax(markdown::SyntaxRole::String).with_diff_bg(bg),
                    ),
                    (
                        ", names.",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "join",
                        Face::syntax(markdown::SyntaxRole::Function).with_diff_bg(bg),
                    ),
                    (
                        "(",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                    (
                        "\", \"",
                        Face::syntax(markdown::SyntaxRole::String).with_diff_bg(bg),
                    ),
                    (
                        "))",
                        Face::syntax(markdown::SyntaxRole::Plain).with_diff_bg(bg),
                    ),
                ]
            }
            6 => vec![(" 35   }", Face::MUTED)],
            _ => Vec::new(),
        }
    };
    let line = markdown::spans(&parts, width)
        .into_iter()
        .next()
        .unwrap_or_default();
    canvas.draw_line_padded(0, 0, &line, theme, false, width as u16);
}

fn run_theme(state: &mut State, arg: &str, _sink: &mut dyn EffectSink) -> bool {
    let root = state.session.preferences.as_ref().and_then(|p| p.root());
    let catalog = theme::load_catalog(root);
    for warning in &catalog.warnings {
        state.log_warning(&format!("Theme file skipped ({warning})"));
    }
    if arg.is_empty() {
        let selected = catalog
            .themes
            .iter()
            .position(|t| t.id == state.theme.id)
            .unwrap_or(0);
        state.overlay = Some(Overlay::Theme(ThemePickerOverlay {
            themes: catalog.themes,
            selected,
            origin: state.theme.clone(),
        }));
    } else if arg.eq_ignore_ascii_case("reload") {
        let reloaded = catalog
            .find(&state.theme.id)
            .unwrap_or_else(|| catalog.default_theme());
        state.theme = reloaded;
        let source_note = if catalog.loaded_files.is_empty() {
            "built-in defaults".to_owned()
        } else {
            format!("{} file(s)", catalog.loaded_files.len())
        };
        let plain = format!("Theme reloaded: {} ({source_note})", state.theme.name);
        state.log_spans(
            &plain,
            vec![
                ("· ".into(), Face::ACCENT),
                (plain.clone(), Face::HIGHLIGHT_BOLD),
            ],
        );
    } else if let Some(chosen) = catalog.find(arg) {
        state.choose_theme(chosen);
    } else {
        state.log("Unknown theme. Use /theme to select a palette or /theme reload.");
    }
    false
}

impl State {
    pub(in crate::tui) fn choose_theme(&mut self, theme: Theme) {
        let theme_id = theme.id.clone();
        let theme_name = theme.name.clone();
        self.theme = theme;
        if let Some(data) = &self.session.preferences {
            if let Err(e) = data.set_theme(&theme_id) {
                self.log_error(&format!("Theme could not be saved: {e}"));
            }
        }
        let plain = format!("Theme: {theme_name}");
        self.log_spans(
            &plain,
            vec![
                ("· ".into(), Face::ACCENT),
                (plain.clone(), Face::HIGHLIGHT_BOLD),
            ],
        );
    }

    pub(in crate::tui) fn handle_theme_key(&mut self, key: event::KeyEvent) {
        if let Some(up) = list_nav_key(&key) {
            self.move_theme_picker(up);
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(Overlay::Theme(picker)) = self.overlay.take() {
                    self.theme = picker.origin;
                }
            }
            KeyCode::Enter => {
                if let Some(Overlay::Theme(mut picker)) = self.overlay.take() {
                    if !picker.themes.is_empty() {
                        let idx = picker.selected.min(picker.themes.len() - 1);
                        let chosen = picker.themes.remove(idx);
                        self.choose_theme(chosen);
                    }
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn move_theme_picker(&mut self, up: bool) {
        let preview = match self.overlay.as_mut() {
            Some(Overlay::Theme(picker)) => picker.move_selection(up),
            _ => None,
        };
        if let Some(theme) = preview {
            self.theme = theme;
        }
    }
}
