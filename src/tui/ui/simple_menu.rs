//! Reusable single-axis list picker and shared overlay list renderer.
use crate::tui::{
    canvas::{Canvas, StyleBits},
    hit_map::HitMap,
    layout::{Placement, Rect},
    theme::Theme,
    transcript::clip,
};
use crossterm::event::{self, KeyCode, KeyModifiers};

/// Recognizes vertical list navigation keys shared by all picker/menu overlays.
/// Returns `Some(true)` for up (`Up`, `k`, `Shift+Tab`) and `Some(false)` for
/// down (`Down`, `Tab`, `j`).
pub(in crate::tui) fn list_nav_key(key: &event::KeyEvent) -> Option<bool> {
    let shift_tab = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && (key.code == KeyCode::BackTab
            || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT)));
    if shift_tab {
        return Some(true);
    }
    match key.code {
        KeyCode::Up => Some(true),
        KeyCode::Char('k') if key.modifiers.is_empty() => Some(true),
        KeyCode::Down | KeyCode::Tab => Some(false),
        KeyCode::Char('j') if key.modifiers.is_empty() => Some(false),
        _ => None,
    }
}

/// Moves a clamped list selection index up or down by one row.
pub(in crate::tui) fn move_index(selected: &mut usize, len: usize, up: bool) {
    if len == 0 {
        *selected = 0;
        return;
    }
    *selected = if up {
        selected.saturating_sub(1)
    } else {
        selected.saturating_add(1).min(len - 1)
    };
}

/// Declarative bottom-anchored placement for a simple vertical list overlay.
pub(in crate::tui) fn simple_list_placement(item_count: usize) -> Placement {
    Placement::BottomAnchored {
        max_h: (item_count.min(8) + 1) as u16,
    }
}

/// A single row in a `SimpleMenu`.
#[derive(Clone, Debug)]
pub(in crate::tui) struct SimpleMenuItem<T> {
    pub label: String,
    pub value: T,
}

/// Reusable single-axis selection menu (move up/down, Enter to confirm, Esc to cancel).
#[derive(Clone, Debug)]
pub(in crate::tui) struct SimpleMenu<T> {
    pub title: String,
    pub items: Vec<SimpleMenuItem<T>>,
    pub selected: usize,
    pub show_default_hints: bool,
}

impl<T> SimpleMenu<T> {
    pub(in crate::tui) fn new(
        title: impl Into<String>,
        items: Vec<SimpleMenuItem<T>>,
        selected: usize,
    ) -> Self {
        let clamped = selected.min(items.len().saturating_sub(1));
        Self {
            title: title.into(),
            items,
            selected: clamped,
            show_default_hints: true,
        }
    }

    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        move_index(&mut self.selected, self.items.len(), up);
    }

    pub(in crate::tui) fn take_selected(&mut self) -> Option<T> {
        if self.items.is_empty() {
            return None;
        }
        let idx = self.selected.min(self.items.len() - 1);
        Some(self.items.remove(idx).value)
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        simple_list_placement(self.items.len())
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        let labels: Vec<&str> = self.items.iter().map(|i| i.label.as_str()).collect();
        render_simple_list(
            &self.title,
            self.show_default_hints,
            &labels,
            self.selected,
            canvas,
            rect,
            hit_map,
            theme,
        )
    }
}

/// Actions emitted by generic single-axis pickers (`Overlay::Picker`).
pub(in crate::tui) enum PickerAction {
    Mode {
        agent: bool,
        yolo: bool,
    },
    Temporary(bool),
    SandboxPreset(Box<crate::agent::sandbox::ExecutionPolicy>),
    Pace(crate::gemini::HumanPace),
    Debug(u8),
    Workspace {
        id: String,
        name: String,
        root_path: Option<String>,
        profile_id: String,
    },
    UserQuestionOption {
        interaction_id: String,
        option_id: String,
        label: String,
    },
    AddAccountProvider {
        provider_id: String,
        provider_name: String,
    },
    LoginWebProvider {
        account_id: Option<String>,
        provider_id: String,
        provider_name: String,
    },
}

/// Shared bottom-anchored list renderer used by simple pickers and feature list overlays.
#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn render_simple_list(
    title: &str,
    show_default_hints: bool,
    labels: &[&str],
    selected: usize,
    canvas: &mut Canvas<'_>,
    rect: Rect,
    _hit_map: &mut HitMap,
    theme: &Theme,
) -> Option<(u16, u16)> {
    if rect.is_empty() {
        return None;
    }
    let w = usize::from(rect.w);
    canvas.clear(theme.text.into(), theme.background.into());

    let hint = if show_default_hints {
        " · ↑↓ select · Enter · Esc"
    } else {
        ""
    };
    let header = clip(&format!(" {title}{hint}"), w);
    canvas.draw_str(
        0,
        0,
        &header,
        theme.accent.into(),
        theme.background.into(),
        StyleBits::NONE,
    );

    let max = usize::from(rect.h.saturating_sub(1)).min(8);
    if max == 0 {
        return None;
    }
    let start = selected.saturating_sub(max.saturating_sub(1));
    for (i, label) in labels.iter().skip(start).take(max).enumerate() {
        let is_selected = start + i == selected;
        let marker = if is_selected { "›" } else { " " };
        let text = clip(&format!(" {marker} {label}"), w);
        let (fg, bg) = if is_selected {
            (theme.selected_text.into(), theme.selected_background.into())
        } else {
            (theme.text.into(), theme.background.into())
        };
        canvas.draw_str(0, 1 + i as u16, &text, fg, bg, StyleBits::NONE);
    }
    None
}
