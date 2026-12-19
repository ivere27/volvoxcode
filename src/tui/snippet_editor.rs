//! Built-in TUI modal overlay editor for creating and editing reusable `#` snippets.

use crate::tui::{
    canvas::Canvas,
    hit_map::HitMap,
    layout::{Placement, Rect},
    markdown::{Face, Span},
    skills::{self, CatalogEntry, EntrySource},
    theme::Theme,
    transcript::clip,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SnippetField {
    Name,
    Summary,
    Tags,
    Scope,
    Body,
}

impl SnippetField {
    const ALL: [Self; 5] = [
        Self::Name,
        Self::Summary,
        Self::Tags,
        Self::Scope,
        Self::Body,
    ];

    fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Summary => "Summary",
            Self::Tags => "Tags",
            Self::Scope => "Scope",
            Self::Body => "Body",
        }
    }

    fn is_text(self) -> bool {
        matches!(self, Self::Name | Self::Summary | Self::Tags)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SnippetEditorAction {
    None,
    Cancel,
    Saved { path: PathBuf, is_new: bool },
}

const WIDE_SPLIT_MIN_WIDTH: usize = 96;

#[derive(Clone, Debug)]
pub(in crate::tui) struct SnippetEditorOverlay {
    pub workspace: PathBuf,
    pub is_new: bool,
    pub original_name: Option<String>,
    pub original_source: Option<EntrySource>,
    pub name: String,
    pub summary: String,
    pub tags: String,
    pub scope: EntrySource,
    pub cursor_char: usize,
    pub body: String,
    pub body_cursor_line: usize,
    pub body_cursor_col: usize,
    pub body_scroll: usize,
    pub focused: SnippetField,
    pub error: Option<String>,
}

impl SnippetEditorOverlay {
    pub(in crate::tui) fn new_snippet(workspace: PathBuf, draft_name: &str) -> Self {
        let clean_name = if draft_name.trim().is_empty() {
            "snippet".to_owned()
        } else {
            draft_name.trim().to_owned()
        };
        let cursor_char = clean_name.chars().count();
        Self {
            workspace,
            is_new: true,
            original_name: None,
            original_source: None,
            name: clean_name,
            summary: String::new(),
            tags: String::new(),
            scope: EntrySource::Workspace,
            cursor_char,
            body: String::new(),
            body_cursor_line: 0,
            body_cursor_col: 0,
            body_scroll: 0,
            focused: SnippetField::Body,
            error: None,
        }
    }

    pub(in crate::tui) fn edit_snippet(workspace: PathBuf, entry: &CatalogEntry) -> Self {
        let body = entry.body.clone();
        let (line, col) = end_of_body(&body);
        Self {
            workspace,
            is_new: false,
            original_name: Some(entry.name.clone()),
            original_source: Some(entry.source),
            name: entry.name.clone(),
            summary: entry.summary.clone(),
            tags: entry.tags.join(", "),
            scope: entry.source,
            cursor_char: entry.name.chars().count(),
            body,
            body_cursor_line: line,
            body_cursor_col: col,
            body_scroll: 0,
            focused: SnippetField::Body,
            error: None,
        }
    }

    pub(in crate::tui) fn placement(&self, workspace: Rect) -> Placement {
        let w = usize::from(workspace.w);
        let avail = usize::from(workspace.h);
        if w < 24 || avail < 4 {
            return Placement::BottomAnchored { max_h: 0 };
        }
        let body_lines_count = self.body_lines().len();
        let desired_body = (4 + body_lines_count.clamp(3, 10)).min(avail.saturating_sub(2).max(1));
        Placement::BottomAnchored {
            max_h: (2 + desired_body) as u16,
        }
    }

    fn active_single_line_mut(&mut self) -> Option<&mut String> {
        match self.focused {
            SnippetField::Name => Some(&mut self.name),
            SnippetField::Summary => Some(&mut self.summary),
            SnippetField::Tags => Some(&mut self.tags),
            SnippetField::Scope | SnippetField::Body => None,
        }
    }

    fn sync_cursor_to_field(&mut self) {
        self.cursor_char = self
            .active_single_line_mut()
            .map_or(0, |s| s.chars().count());
    }

    fn set_focus(&mut self, next: SnippetField) {
        self.focused = next;
        self.error = None;
        self.sync_cursor_to_field();
    }

    fn effective_summary(&self) -> String {
        if self.summary.trim().is_empty() {
            self.body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .chars()
                .take(80)
                .collect()
        } else {
            self.summary.trim().to_owned()
        }
    }

    fn target_path_preview(&self) -> String {
        let safe_name = skills::sanitize_name(if self.name.trim().is_empty() {
            "snippet"
        } else {
            self.name.trim()
        });
        match self.scope {
            EntrySource::Workspace => format!(".volvoxcode/snippets/{safe_name}.md"),
            EntrySource::Global => format!("~/.volvoxcode/snippets/{safe_name}.md"),
        }
    }

    fn body_lines(&self) -> Vec<String> {
        if self.body.is_empty() {
            vec![String::new()]
        } else {
            self.body.split('\n').map(str::to_owned).collect()
        }
    }

    fn sync_body_from_lines(&mut self, lines: &[String]) {
        self.body = lines.join("\n");
    }

    fn clamp_body_cursor(&mut self) {
        let lines = self.body_lines();
        self.body_cursor_line = self.body_cursor_line.min(lines.len().saturating_sub(1));
        let line_chars = lines[self.body_cursor_line].chars().count();
        self.body_cursor_col = self.body_cursor_col.min(line_chars);
    }

    fn insert_body_char(&mut self, ch: char) {
        let mut lines = self.body_lines();
        self.clamp_body_cursor();
        let line = &mut lines[self.body_cursor_line];
        let byte_idx = char_to_byte_idx(line, self.body_cursor_col);
        line.insert(byte_idx, ch);
        self.body_cursor_col += 1;
        self.sync_body_from_lines(&lines);
    }

    fn insert_body_newline(&mut self) {
        let mut lines = self.body_lines();
        self.clamp_body_cursor();
        let line = lines[self.body_cursor_line].clone();
        let byte_idx = char_to_byte_idx(&line, self.body_cursor_col);
        let (left, right) = line.split_at(byte_idx);
        lines[self.body_cursor_line] = left.to_owned();
        lines.insert(self.body_cursor_line + 1, right.to_owned());
        self.body_cursor_line += 1;
        self.body_cursor_col = 0;
        self.sync_body_from_lines(&lines);
    }

    fn backspace_body(&mut self) {
        let mut lines = self.body_lines();
        self.clamp_body_cursor();
        if self.body_cursor_col > 0 {
            let line = &mut lines[self.body_cursor_line];
            let start = char_to_byte_idx(line, self.body_cursor_col - 1);
            let end = char_to_byte_idx(line, self.body_cursor_col);
            line.replace_range(start..end, "");
            self.body_cursor_col -= 1;
        } else if self.body_cursor_line > 0 {
            let current = lines.remove(self.body_cursor_line);
            self.body_cursor_line -= 1;
            let prev_chars = lines[self.body_cursor_line].chars().count();
            lines[self.body_cursor_line].push_str(&current);
            self.body_cursor_col = prev_chars;
        }
        self.sync_body_from_lines(&lines);
    }

    fn delete_body_char(&mut self) {
        let mut lines = self.body_lines();
        self.clamp_body_cursor();
        let line_chars = lines[self.body_cursor_line].chars().count();
        if self.body_cursor_col < line_chars {
            let line = &mut lines[self.body_cursor_line];
            let start = char_to_byte_idx(line, self.body_cursor_col);
            let end = char_to_byte_idx(line, self.body_cursor_col + 1);
            line.replace_range(start..end, "");
        } else if self.body_cursor_line + 1 < lines.len() {
            let next = lines.remove(self.body_cursor_line + 1);
            lines[self.body_cursor_line].push_str(&next);
        }
        self.sync_body_from_lines(&lines);
    }

    fn parse_tags_input(&self) -> Vec<String> {
        self.tags
            .split([',', ' '])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn save(&mut self) -> Result<PathBuf, String> {
        let trimmed_name = self.name.trim();
        if trimmed_name.is_empty() {
            return Err("Snippet name is required.".to_owned());
        }
        if self.body.trim().is_empty() {
            return Err("Snippet body cannot be empty.".to_owned());
        }
        let tags = self.parse_tags_input();
        let summary = if self.summary.trim().is_empty() {
            self.body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .chars()
                .take(80)
                .collect()
        } else {
            self.summary.trim().to_owned()
        };
        let saved_path = skills::save_snippet(
            &self.workspace,
            self.scope,
            trimmed_name,
            &summary,
            &tags,
            &self.body,
        )?;

        if let (Some(orig_name), Some(orig_source)) = (&self.original_name, self.original_source) {
            let orig_safe = skills::sanitize_name(orig_name);
            let new_safe = skills::sanitize_name(trimmed_name);
            if orig_source != self.scope || orig_safe != new_safe {
                if let Err(err) = skills::delete_snippet(&self.workspace, orig_source, orig_name) {
                    return Err(format!(
                        "Saved snippet, but failed to remove old file: {err}"
                    ));
                }
            }
        }
        Ok(saved_path)
    }

    pub(in crate::tui) fn handle_paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        match self.focused {
            SnippetField::Name | SnippetField::Summary | SnippetField::Tags => {
                let cleaned: String = normalized
                    .chars()
                    .filter(|c| *c != '\n' && !c.is_control())
                    .collect();
                let cursor = self.cursor_char;
                if let Some(field) = self.active_single_line_mut() {
                    let byte_idx = char_to_byte_idx(field, cursor);
                    field.insert_str(byte_idx, &cleaned);
                    self.cursor_char = cursor + cleaned.chars().count();
                }
            }
            SnippetField::Scope => {}
            SnippetField::Body => {
                for ch in normalized.chars() {
                    if ch == '\n' {
                        self.insert_body_newline();
                    } else if !ch.is_control() || ch == '\t' {
                        self.insert_body_char(ch);
                    }
                }
            }
        }
        self.error = None;
    }

    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> SnippetEditorAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => SnippetEditorAction::Cancel,
            KeyCode::Char('s') if ctrl && !alt => match self.save() {
                Ok(path) => SnippetEditorAction::Saved {
                    path,
                    is_new: self.is_new,
                },
                Err(msg) => {
                    self.error = Some(msg);
                    SnippetEditorAction::None
                }
            },
            KeyCode::BackTab => {
                let prev = self.focused.prev();
                self.set_focus(prev);
                SnippetEditorAction::None
            }
            KeyCode::Tab => {
                if self.focused == SnippetField::Body {
                    self.insert_body_char(' ');
                    self.insert_body_char(' ');
                } else {
                    let next = self.focused.next();
                    self.set_focus(next);
                }
                SnippetEditorAction::None
            }
            KeyCode::Left if self.focused == SnippetField::Scope => {
                self.scope = match self.scope {
                    EntrySource::Workspace => EntrySource::Global,
                    EntrySource::Global => EntrySource::Workspace,
                };
                self.error = None;
                SnippetEditorAction::None
            }
            KeyCode::Right if self.focused == SnippetField::Scope => {
                self.scope = match self.scope {
                    EntrySource::Workspace => EntrySource::Global,
                    EntrySource::Global => EntrySource::Workspace,
                };
                self.error = None;
                SnippetEditorAction::None
            }
            KeyCode::Char(' ') if self.focused == SnippetField::Scope && !ctrl && !alt => {
                self.scope = match self.scope {
                    EntrySource::Workspace => EntrySource::Global,
                    EntrySource::Global => EntrySource::Workspace,
                };
                self.error = None;
                SnippetEditorAction::None
            }
            KeyCode::Left if !ctrl && !alt => {
                if self.focused == SnippetField::Body {
                    if self.body_cursor_col > 0 {
                        self.body_cursor_col -= 1;
                    } else if self.body_cursor_line > 0 {
                        self.body_cursor_line -= 1;
                        self.body_cursor_col =
                            self.body_lines()[self.body_cursor_line].chars().count();
                    }
                } else if self.active_single_line_mut().is_some() {
                    self.cursor_char = self.cursor_char.saturating_sub(1);
                }
                SnippetEditorAction::None
            }
            KeyCode::Right if !ctrl && !alt => {
                if self.focused == SnippetField::Body {
                    let lines = self.body_lines();
                    let len = lines[self.body_cursor_line].chars().count();
                    if self.body_cursor_col < len {
                        self.body_cursor_col += 1;
                    } else if self.body_cursor_line + 1 < lines.len() {
                        self.body_cursor_line += 1;
                        self.body_cursor_col = 0;
                    }
                } else if let Some(field) = self.active_single_line_mut() {
                    let len = field.chars().count();
                    self.cursor_char = (self.cursor_char + 1).min(len);
                }
                SnippetEditorAction::None
            }
            KeyCode::Home | KeyCode::Char('a') if (key.code == KeyCode::Home || ctrl) && !alt => {
                if self.focused == SnippetField::Body {
                    self.body_cursor_col = 0;
                } else if self.active_single_line_mut().is_some() {
                    self.cursor_char = 0;
                }
                SnippetEditorAction::None
            }
            KeyCode::End | KeyCode::Char('e') if (key.code == KeyCode::End || ctrl) && !alt => {
                if self.focused == SnippetField::Body {
                    self.body_cursor_col = self.body_lines()[self.body_cursor_line].chars().count();
                } else if let Some(field) = self.active_single_line_mut() {
                    self.cursor_char = field.chars().count();
                }
                SnippetEditorAction::None
            }
            KeyCode::Char('u') if ctrl && !alt => {
                self.error = None;
                if self.focused == SnippetField::Body {
                    let mut lines = self.body_lines();
                    self.clamp_body_cursor();
                    let start =
                        char_to_byte_idx(&lines[self.body_cursor_line], self.body_cursor_col);
                    lines[self.body_cursor_line].drain(..start);
                    self.body_cursor_col = 0;
                    self.sync_body_from_lines(&lines);
                } else if self.focused.is_text() {
                    let cursor = self.cursor_char;
                    if let Some(field) = self.active_single_line_mut() {
                        let start = char_to_byte_idx(field, cursor);
                        field.drain(..start);
                    }
                    self.cursor_char = 0;
                }
                SnippetEditorAction::None
            }
            KeyCode::Up if ctrl && !alt => {
                let prev = self.focused.prev();
                self.set_focus(prev);
                SnippetEditorAction::None
            }
            KeyCode::Down if ctrl && !alt => {
                let next = self.focused.next();
                self.set_focus(next);
                SnippetEditorAction::None
            }
            KeyCode::Up if !ctrl && !alt => {
                if self.focused == SnippetField::Body {
                    if self.body_cursor_line > 0 {
                        self.body_cursor_line -= 1;
                        self.clamp_body_cursor();
                        if self.body_cursor_line < self.body_scroll {
                            self.body_scroll = self.body_cursor_line;
                        }
                    } else {
                        self.set_focus(SnippetField::Scope);
                    }
                } else {
                    let prev = self.focused.prev();
                    self.set_focus(prev);
                }
                SnippetEditorAction::None
            }
            KeyCode::Down if !ctrl && !alt => {
                if self.focused == SnippetField::Body {
                    let total = self.body_lines().len();
                    if self.body_cursor_line + 1 < total {
                        self.body_cursor_line += 1;
                        self.clamp_body_cursor();
                    }
                } else {
                    let next = self.focused.next();
                    self.set_focus(next);
                }
                SnippetEditorAction::None
            }
            KeyCode::Enter if self.focused == SnippetField::Body => {
                self.insert_body_newline();
                self.error = None;
                SnippetEditorAction::None
            }
            KeyCode::Enter => {
                let next = self.focused.next();
                self.set_focus(next);
                SnippetEditorAction::None
            }
            KeyCode::Backspace => {
                self.error = None;
                if self.focused == SnippetField::Body {
                    self.backspace_body();
                } else if self.focused.is_text() {
                    let cursor = self.cursor_char;
                    let mut next_cursor = cursor;
                    if let Some(field) = self.active_single_line_mut() {
                        let clamped = cursor.min(field.chars().count());
                        if clamped > 0 {
                            let start = char_to_byte_idx(field, clamped - 1);
                            let end = char_to_byte_idx(field, clamped);
                            field.replace_range(start..end, "");
                            next_cursor = clamped - 1;
                        }
                    }
                    self.cursor_char = next_cursor;
                }
                SnippetEditorAction::None
            }
            KeyCode::Delete => {
                self.error = None;
                if self.focused == SnippetField::Body {
                    self.delete_body_char();
                } else if self.focused.is_text() {
                    let cursor = self.cursor_char;
                    if let Some(field) = self.active_single_line_mut() {
                        let clamped = cursor.min(field.chars().count());
                        let len = field.chars().count();
                        if clamped < len {
                            let start = char_to_byte_idx(field, clamped);
                            let end = char_to_byte_idx(field, clamped + 1);
                            field.replace_range(start..end, "");
                        }
                    }
                }
                SnippetEditorAction::None
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                self.error = None;
                if self.focused == SnippetField::Body {
                    self.insert_body_char(c);
                } else if self.focused.is_text() {
                    let cursor = self.cursor_char;
                    let mut next_cursor = cursor;
                    if let Some(field) = self.active_single_line_mut() {
                        let clamped = cursor.min(field.chars().count());
                        let byte_idx = char_to_byte_idx(field, clamped);
                        field.insert(byte_idx, c);
                        next_cursor = clamped + 1;
                    }
                    self.cursor_char = next_cursor;
                }
                SnippetEditorAction::None
            }
            _ => SnippetEditorAction::None,
        }
    }

    fn build_preview_lines(&self, width: usize) -> Vec<Vec<Span>> {
        if width < 16 {
            return Vec::new();
        }
        let val_w = width.saturating_sub(11);
        let kv = |k: &str, v: String, face: Face| -> Vec<Span> {
            vec![
                Span {
                    text: format!(" {k:<9}"),
                    face: Face::MUTED,
                },
                Span {
                    text: clip(&v, val_w),
                    face,
                },
            ]
        };
        let tags = self.parse_tags_input();
        let tags_preview = if tags.is_empty() {
            "(none)".to_owned()
        } else {
            tags.join(", ")
        };
        let summary_preview = {
            let s = self.effective_summary();
            if s.is_empty() {
                "(enter body for auto summary)".to_owned()
            } else if self.summary.trim().is_empty() {
                format!("{s} (auto)")
            } else {
                s
            }
        };
        let mut lines = vec![
            vec![Span {
                text: clip(" Live Preview", width),
                face: Face::HEADING,
            }],
            kv("File", self.target_path_preview(), Face::HIGHLIGHT),
            kv(
                "Scope",
                match self.scope {
                    EntrySource::Workspace => "workspace".to_owned(),
                    EntrySource::Global => "global".to_owned(),
                },
                Face::TEXT,
            ),
            kv("Summary", summary_preview, Face::TEXT),
            kv("Tags", tags_preview, Face::MUTED),
        ];
        if let (Some(orig_name), Some(orig_source)) = (&self.original_name, self.original_source) {
            let orig_safe = skills::sanitize_name(orig_name);
            let new_safe = skills::sanitize_name(if self.name.trim().is_empty() {
                "snippet"
            } else {
                self.name.trim()
            });
            if orig_source != self.scope || orig_safe != new_safe {
                lines.push(vec![Span {
                    text: clip(&format!(" moves from {orig_safe}.md"), width),
                    face: Face::ACCENT,
                }]);
            }
        }
        lines
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        _hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        let w = usize::from(rect.w);
        let h = usize::from(rect.h);
        if w < 24 || h < 3 {
            return None;
        }
        canvas.clear(theme.text.into(), theme.background.into());

        let wide = w >= WIDE_SPLIT_MIN_WIDTH;
        let left_w = if wide { (w * 60 / 100).max(52) } else { w };
        let right_w = if wide {
            w.saturating_sub(left_w + 1)
        } else {
            0
        };
        let preview_lines = if wide {
            self.build_preview_lines(right_w)
        } else {
            Vec::new()
        };

        // Header row (matches API Provider form)
        let title = if self.is_new {
            " New Snippet · ↑↓/Tab field · ←→ scope · Ctrl+S save · Esc cancel".to_owned()
        } else {
            let label = self.original_name.as_deref().unwrap_or(self.name.as_str());
            format!(" Edit Snippet ({label}) · ↑↓/Tab field · ←→ scope · Ctrl+S save · Esc cancel")
        };
        canvas.draw_line_padded(
            0,
            0,
            &[Span {
                text: clip(&title, w),
                face: Face::ACCENT_BOLD,
            }],
            theme,
            false,
            rect.w,
        );

        let desired_body = h.saturating_sub(2).max(1);
        if wide {
            canvas.draw_vline(
                left_w as u16,
                1,
                desired_body as u16,
                '│',
                theme.subtle.into(),
                theme.background.into(),
            );
        }

        let meta_fields = [
            (
                SnippetField::Name,
                self.name.as_str(),
                "e.g. review-checklist",
            ),
            (
                SnippetField::Summary,
                self.summary.as_str(),
                "optional (auto from body)",
            ),
            (
                SnippetField::Tags,
                self.tags.as_str(),
                "optional, comma-separated",
            ),
        ];

        let mut cursor_pos = None;
        let mut row_i = 0usize;
        for (field, raw, placeholder) in meta_fields {
            if row_i >= desired_body {
                break;
            }
            let focused = self.focused == field;
            let marker = if focused { " › " } else { "   " };
            let label = format!("{:<11}", field.label());
            let mut spans = vec![
                Span {
                    text: marker.into(),
                    face: if focused {
                        Face::ACCENT_BOLD
                    } else {
                        Face::MUTED
                    },
                },
                Span {
                    text: label,
                    face: if focused {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::MUTED
                    },
                },
                Span {
                    text: " ".into(),
                    face: Face::TEXT,
                },
            ];
            let prefix_w: usize = spans.iter().map(|s| s.text.width()).sum();
            let value_w = left_w.saturating_sub(prefix_w + 1);
            let row_cursor = if raw.is_empty() {
                spans.push(Span {
                    text: clip(placeholder, value_w),
                    face: Face::MUTED,
                });
                focused.then_some(prefix_w)
            } else {
                let clipped = clip(raw, value_w);
                spans.push(Span {
                    text: clipped,
                    face: if focused { Face::TEXT } else { Face::HIGHLIGHT },
                });
                focused.then(|| {
                    let byte_idx = char_to_byte_idx(raw, self.cursor_char);
                    prefix_w + raw[..byte_idx].width().min(value_w)
                })
            };
            let local_y = 1 + row_i as u16;
            if let Some(col) = row_cursor {
                cursor_pos = Some((
                    rect.x + col.min(left_w.saturating_sub(1)) as u16,
                    rect.y + local_y,
                ));
            }
            self.draw_split_row(
                canvas,
                rect,
                local_y,
                wide,
                left_w,
                right_w,
                &spans,
                &preview_lines,
                row_i,
                theme,
            );
            row_i += 1;
        }

        if row_i < desired_body {
            let focused = self.focused == SnippetField::Scope;
            let marker = if focused { " › " } else { "   " };
            let mut spans = vec![
                Span {
                    text: marker.into(),
                    face: if focused {
                        Face::ACCENT_BOLD
                    } else {
                        Face::MUTED
                    },
                },
                Span {
                    text: "Scope      ".into(),
                    face: if focused {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::MUTED
                    },
                },
                Span {
                    text: " ".into(),
                    face: Face::TEXT,
                },
            ];
            let (ws_text, ws_face, gl_text, gl_face) = match self.scope {
                EntrySource::Workspace => (
                    "[Workspace]",
                    if focused {
                        Face::ACCENT_BOLD
                    } else {
                        Face::HIGHLIGHT_BOLD
                    },
                    "Global",
                    Face::MUTED,
                ),
                EntrySource::Global => (
                    "Workspace",
                    Face::MUTED,
                    "[Global]",
                    if focused {
                        Face::ACCENT_BOLD
                    } else {
                        Face::HIGHLIGHT_BOLD
                    },
                ),
            };
            spans.push(Span {
                text: ws_text.into(),
                face: ws_face,
            });
            spans.push(Span {
                text: "  ".into(),
                face: Face::TEXT,
            });
            spans.push(Span {
                text: gl_text.into(),
                face: gl_face,
            });
            let local_y = 1 + row_i as u16;
            self.draw_split_row(
                canvas,
                rect,
                local_y,
                wide,
                left_w,
                right_w,
                &spans,
                &preview_lines,
                row_i,
                theme,
            );
            row_i += 1;
        }

        if row_i < desired_body {
            let body_focused = self.focused == SnippetField::Body;
            let marker = if body_focused { " › " } else { "   " };
            let body_header = vec![
                Span {
                    text: marker.into(),
                    face: if body_focused {
                        Face::ACCENT_BOLD
                    } else {
                        Face::MUTED
                    },
                },
                Span {
                    text: "Body       ".into(),
                    face: if body_focused {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::MUTED
                    },
                },
                Span {
                    text: " Tab: 2sp · Ctrl+↑↓: field".into(),
                    face: Face::MUTED,
                },
            ];
            let local_y = 1 + row_i as u16;
            self.draw_split_row(
                canvas,
                rect,
                local_y,
                wide,
                left_w,
                right_w,
                &body_header,
                &preview_lines,
                row_i,
                theme,
            );
            row_i += 1;

            let lines = self.body_lines();
            let avail_h = desired_body.saturating_sub(row_i).max(1);
            let scroll = if self.body_cursor_line >= self.body_scroll + avail_h {
                self.body_cursor_line + 1 - avail_h
            } else {
                self.body_scroll
            };
            let text_w = left_w.saturating_sub(6).max(1);
            for i in 0..avail_h {
                if row_i >= desired_body {
                    break;
                }
                let line_idx = scroll + i;
                let content = lines.get(line_idx).map(String::as_str).unwrap_or("");
                let clipped = clip(content, text_w);
                let line_spans = vec![
                    Span {
                        text: format!("   {:>2} ", line_idx + 1),
                        face: Face::MUTED,
                    },
                    Span {
                        text: clipped,
                        face: Face::TEXT,
                    },
                ];
                let local_y = 1 + row_i as u16;
                let is_cursor_line = body_focused && line_idx == self.body_cursor_line;
                let left_spans = line_spans;
                if wide {
                    let mut left_c = canvas.sub(Rect::new(0, local_y, left_w as u16, 1));
                    left_c.draw_line_padded(
                        0,
                        0,
                        &left_spans,
                        theme,
                        is_cursor_line,
                        left_w as u16,
                    );
                    let right_spans = preview_lines.get(row_i).map(Vec::as_slice).unwrap_or(&[]);
                    let mut right_c =
                        canvas.sub(Rect::new((left_w + 1) as u16, local_y, right_w as u16, 1));
                    right_c.draw_line_padded(0, 0, right_spans, theme, false, right_w as u16);
                } else {
                    canvas.draw_line_padded(0, local_y, &left_spans, theme, is_cursor_line, rect.w);
                }
                if is_cursor_line {
                    let col_w = content
                        .chars()
                        .take(self.body_cursor_col)
                        .collect::<String>()
                        .width() as u16;
                    cursor_pos = Some((
                        rect.x + 6 + col_w.min(left_w.saturating_sub(7) as u16),
                        rect.y + local_y,
                    ));
                }
                row_i += 1;
            }
        }

        // Footer row (matches API Provider form)
        let footer_y = 1 + desired_body as u16;
        let footer_spans = if let Some(err) = &self.error {
            vec![Span {
                text: clip(&format!(" ✗ {err}"), w),
                face: Face::DANGER_BOLD,
            }]
        } else {
            vec![
                Span {
                    text: " [Ctrl+S Save]  ".into(),
                    face: Face::HIGHLIGHT_BOLD,
                },
                Span {
                    text: "[Esc Cancel]".into(),
                    face: Face::MUTED,
                },
            ]
        };
        canvas.draw_line_padded(0, footer_y, &footer_spans, theme, false, rect.w);

        cursor_pos
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_split_row(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        local_y: u16,
        wide: bool,
        left_w: usize,
        right_w: usize,
        left_spans: &[Span],
        preview_lines: &[Vec<Span>],
        row_i: usize,
        theme: &Theme,
    ) {
        let _ = rect;
        if wide {
            let mut left_c = canvas.sub(Rect::new(0, local_y, left_w as u16, 1));
            left_c.draw_line_padded(0, 0, left_spans, theme, false, left_w as u16);
            let right_spans = preview_lines.get(row_i).map(Vec::as_slice).unwrap_or(&[]);
            let mut right_c =
                canvas.sub(Rect::new((left_w + 1) as u16, local_y, right_w as u16, 1));
            right_c.draw_line_padded(0, 0, right_spans, theme, false, right_w as u16);
        } else {
            canvas.draw_line_padded(0, local_y, left_spans, theme, false, canvas.width());
        }
    }
}

fn end_of_body(body: &str) -> (usize, usize) {
    if body.is_empty() {
        return (0, 0);
    }
    let lines: Vec<&str> = body.split('\n').collect();
    let last_idx = lines.len().saturating_sub(1);
    let last_cols = lines[last_idx].chars().count();
    (last_idx, last_cols)
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(idx, _)| idx)
}
