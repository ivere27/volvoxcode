//! Terminal color theme picker (`/theme`) with live preview, Esc restore, and wide split preview.
use super::CommandSpec;
use crate::{
    domain::{Result, ServiceError},
    tui::{
        layout::FrameLayout,
        markdown::{self, Face},
        reducer::{EffectSink, State},
        theme::{self, Theme},
        transcript::clip,
        ui::{
            overlay::Overlay,
            simple_menu::{list_nav_key, move_index, render_simple_list},
        },
    },
};
use crossterm::{
    cursor,
    event::{self, KeyCode},
    queue,
    style::{self, Stylize},
};
use std::io::Write;
use unicode_width::UnicodeWidthStr;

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

    pub(in crate::tui) fn render(
        &self,
        active_theme: &Theme,
        out: &mut impl Write,
        layout: FrameLayout,
    ) -> Result<()> {
        let w = usize::from(layout.width);
        let anchor = layout.transcript.end();
        let top_bound = layout.transcript.start + u16::from(layout.header.len > 0);
        let avail_total = usize::from(anchor.saturating_sub(top_bound));
        let max = avail_total.min(8);
        if max == 0 {
            return Ok(());
        }
        if w >= 68 {
            const PREVIEW_ROWS: usize = 6;
            let content_rows = self.themes.len().max(PREVIEW_ROWS).min(max);
            let start = self.selected.saturating_sub(content_rows.saturating_sub(1));
            let visible: Vec<_> = self.themes.iter().skip(start).take(content_rows).collect();
            let has_footer_hint = visible.len() < content_rows;
            let top = anchor.saturating_sub((content_rows + 1) as u16);
            let left_w = (w * 36 / 100).clamp(24, 34);
            let preview_w = w.saturating_sub(left_w + 1);

            let header_text = clip(
                if has_footer_hint {
                    " Theme"
                } else {
                    " Theme · ↑↓ · Enter · Esc"
                },
                left_w,
            );
            let header_pad = " ".repeat(left_w.saturating_sub(header_text.width()));
            queue!(
                out,
                cursor::MoveTo(0, top),
                style::Print(
                    format!("{header_text}{header_pad}")
                        .with(active_theme.accent)
                        .on(active_theme.background)
                ),
                style::Print("│".with(active_theme.subtle).on(active_theme.background))
            )
            .map_err(ServiceError::storage)?;
            render_theme_preview_row(active_theme, out, 0, preview_w, true)?;

            for row_idx in 0..content_rows {
                queue!(out, cursor::MoveTo(0, top + 1 + row_idx as u16))
                    .map_err(ServiceError::storage)?;
                if let Some(theme_item) = visible.get(row_idx) {
                    let selected = start + row_idx == self.selected;
                    let text = clip(
                        &format!(" {} {}", if selected { "›" } else { " " }, theme_item.name),
                        left_w,
                    );
                    let pad = " ".repeat(left_w.saturating_sub(text.width()));
                    let cell = format!("{text}{pad}");
                    queue!(
                        out,
                        style::Print(if selected {
                            cell.with(active_theme.selected_text)
                                .on(active_theme.selected_background)
                        } else {
                            cell.with(active_theme.text).on(active_theme.background)
                        })
                    )
                    .map_err(ServiceError::storage)?;
                } else {
                    let hint = if row_idx + 1 == content_rows {
                        clip(" Enter select · Esc cancel", left_w)
                    } else {
                        String::new()
                    };
                    let pad = " ".repeat(left_w.saturating_sub(hint.width()));
                    queue!(
                        out,
                        style::Print(
                            format!("{hint}{pad}")
                                .with(active_theme.muted)
                                .on(active_theme.background)
                        )
                    )
                    .map_err(ServiceError::storage)?;
                }
                queue!(
                    out,
                    style::Print("│".with(active_theme.subtle).on(active_theme.background))
                )
                .map_err(ServiceError::storage)?;
                render_theme_preview_row(active_theme, out, row_idx, preview_w, false)?;
            }
            return Ok(());
        }

        let labels: Vec<&str> = self.themes.iter().map(|t| t.name.as_str()).collect();
        render_simple_list(
            "Theme",
            true,
            &labels,
            self.selected,
            out,
            layout,
            active_theme,
        )
    }
}

fn render_theme_preview_row(
    theme: &Theme,
    out: &mut impl Write,
    row: usize,
    width: usize,
    is_header: bool,
) -> Result<()> {
    if width == 0 {
        return Ok(());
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
            1 => {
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
            2 => {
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
            3 => vec![
                (" 33     ", Face::MUTED),
                ("let", Face::syntax(markdown::SyntaxRole::Keyword)),
                (" label = ", Face::TEXT),
                ("\"active\"", Face::syntax(markdown::SyntaxRole::String)),
                ("; ", Face::TEXT),
                ("// badge", Face::syntax(markdown::SyntaxRole::Comment)),
            ],
            4 => {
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
            5 => vec![(" 35   }", Face::MUTED)],
            _ => Vec::new(),
        }
    };
    let line = markdown::spans(&parts, width)
        .into_iter()
        .next()
        .unwrap_or_default();
    markdown::write_clipped_padded_line(out, &line, false, width, width, theme)
        .map_err(ServiceError::storage)?;
    Ok(())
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
