//! Single-line UTF-8 text input with cursor movement for TUI prompts.
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::tui) struct LineInput {
    pub text: String,
    /// Byte offset into `text`, always on a UTF-8 char boundary.
    pub cursor: usize,
}

impl LineInput {
    pub(in crate::tui) fn new(text: String) -> Self {
        let cursor = text.len();
        Self { text, cursor }
    }

    pub(in crate::tui) fn as_str(&self) -> &str {
        &self.text
    }

    pub(in crate::tui) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(in crate::tui) fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub(in crate::tui) fn insert_char(&mut self, ch: char, max_chars: usize) {
        if !ch.is_control() && self.text.chars().count() < max_chars {
            self.text.insert(self.cursor, ch);
            self.cursor += ch.len_utf8();
        }
    }

    pub(in crate::tui) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.remove(idx);
            self.cursor = idx;
        }
    }

    pub(in crate::tui) fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub(in crate::tui) fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }

    pub(in crate::tui) fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub(in crate::tui) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(in crate::tui) fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub(in crate::tui) fn cursor_width(&self) -> usize {
        self.text[..self.cursor].width()
    }
}
