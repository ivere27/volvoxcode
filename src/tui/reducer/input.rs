use super::{EffectSink, State};
use crate::tui::{
    editor::Draft,
    mentions::{self, MentionKind, MentionMatch, MentionPopup},
    preferences,
    worker::Command,
};
use crossterm::event::{self, MouseButton, MouseEventKind};

impl State {
    pub(in crate::tui) fn load_history(&mut self) {
        if let Some(data) = &self.preferences {
            let history_res = data.history(&self.options.account, &self.options.workspace);
            let recents_res = data.recent_mentions(&self.options.workspace);
            match history_res {
                Ok(items) => self.history = items,
                Err(e) => self.log(&format!("History: {e}")),
            }
            if let Ok(recents) = recents_res {
                self.recent_mentions = recents;
            }
        }
        self.history_index = self.history.len();
        self.saved_draft.clear();
    }

    pub(in crate::tui) fn remember_mention(&mut self, mention: preferences::RecentMention) {
        if mention.display.is_empty() || self.recent_mentions.first() == Some(&mention) {
            return;
        }
        preferences::push_recent_mention(&mut self.recent_mentions, &mention);
        if let Some(data) = &self.preferences {
            if let Ok(items) = data.record_recent_mention(&self.options.workspace, &mention) {
                self.recent_mentions = items;
            }
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn remember(&mut self, input: &str) {
        self.remember_draft(&Draft::plain(input.to_owned()));
    }

    pub(in crate::tui) fn remember_draft(&mut self, input: &Draft) {
        preferences::append(&mut self.history, input);
        if let Some(data) = &self.preferences {
            match data.record(&self.options.account, &self.options.workspace, input) {
                Ok(items) => self.history = items,
                Err(e) => self.log(&format!("History could not be saved: {e}")),
            }
        }
        self.history_index = self.history.len();
        self.saved_draft.clear();
    }

    pub(in crate::tui) fn previous_input(&mut self) {
        if self.history.is_empty() {
            return;
        }
        if self.history_index == self.history.len() {
            self.saved_draft = self.editor.draft();
        }
        self.history_index = self.history_index.saturating_sub(1);
        self.editor
            .restore(self.history[self.history_index].clone());
        self.clear_mention();
    }

    pub(in crate::tui) fn next_input(&mut self) {
        if self.history_index >= self.history.len() {
            return;
        }
        self.history_index += 1;
        self.editor.restore(
            self.history
                .get(self.history_index)
                .cloned()
                .unwrap_or_else(|| self.saved_draft.clone()),
        );
        self.clear_mention();
    }

    pub(in crate::tui) fn paste(&mut self, text: &str) {
        if !self.editor.paste(text) {
            self.log("Paste exceeds the 48,000-byte input limit; your draft is unchanged. Save the text to a file and attach it with @path.");
        }
        self.completion = None;
        self.clear_mention();
    }

    pub(in crate::tui) fn clear_mention(&mut self) {
        self.mention = None;
        self.mention_dismissed = None;
    }

    pub(in crate::tui) fn mention_loading(&self) -> bool {
        self.mention.as_ref().is_some_and(|m| m.loading)
    }

    pub(in crate::tui) fn blocking_prompt(&self) -> bool {
        self.history_clear_confirmation.is_some()
            || self.account_add_prompt.is_some()
            || self.account_rename_prompt.is_some()
    }

    pub(in crate::tui) fn mention_panel_rows(&self) -> usize {
        if self.menu.is_some() || self.blocking_prompt() || self.provider_form.is_some() {
            return 0;
        }
        self.mention.as_ref().map_or(0, MentionPopup::desired_rows)
    }

    pub(in crate::tui) fn refresh_mention(&mut self, sink: &mut dyn EffectSink) {
        let Some(parsed) = mentions::parse_at_cursor(&self.editor) else {
            self.mention = None;
            self.mention_dismissed = None;
            return;
        };
        let prefix = &self.editor.text[..parsed.start];
        if self
            .mention_dismissed
            .as_ref()
            .is_some_and(|(start, dismissed_prefix)| {
                *start == parsed.start && dismissed_prefix == prefix
            })
        {
            return;
        }
        self.mention_dismissed = None;
        let unchanged = self.mention.as_ref().is_some_and(|m| {
            m.start == parsed.start
                && m.end == parsed.end
                && m.query == parsed.query
                && m.bracketed == parsed.bracketed
        });
        if unchanged {
            return;
        }
        let request_id = self.next_mention_id;
        self.next_mention_id = self.next_mention_id.saturating_add(1);
        let popup = MentionPopup::new(&parsed, request_id, self.mention.as_ref());
        self.mention = Some(popup);
        self.send(
            sink,
            Command::SearchMentions {
                id: request_id,
                workspace: self.options.workspace.clone(),
                query: parsed.query,
                recent: self.recent_mentions.clone(),
            },
        );
    }

    pub(in crate::tui) fn dismiss_mention(&mut self) {
        if let Some(m) = self.mention.take() {
            let prefix = self
                .editor
                .text
                .get(..m.start)
                .unwrap_or_default()
                .to_owned();
            self.mention_dismissed = Some((m.start, prefix));
        }
    }

    pub(in crate::tui) fn move_mention(&mut self, up: bool) {
        if let Some(m) = self.mention.as_mut() {
            m.move_selection(up);
        }
    }

    fn apply_mention_match(
        &mut self,
        start: usize,
        end: usize,
        matched: &MentionMatch,
        sink: &mut dyn EffectSink,
    ) {
        let replace_end = if matched.kind != MentionKind::Dir
            && self
                .editor
                .text
                .get(end..)
                .is_some_and(|s| s.starts_with(']'))
        {
            end + 1
        } else {
            end
        };
        let trailing_space = matched.kind != MentionKind::Dir
            && !self
                .editor
                .text
                .get(replace_end..)
                .is_some_and(|s| s.starts_with([' ', '\t']));
        let insertion = matched.format_insertion(trailing_space);
        self.editor.replace(start..replace_end, &insertion);
        self.mention_dismissed = None;
        if matched.kind == MentionKind::Dir {
            self.refresh_mention(sink);
        } else {
            let recent = match matched.kind {
                MentionKind::File => {
                    if crate::input::is_glob_pattern(&matched.display) {
                        None
                    } else {
                        Some(preferences::RecentMention {
                            display: matched.display.clone(),
                            kind: preferences::RecentMentionKind::File,
                            detail: matched.detail.clone(),
                        })
                    }
                }
                MentionKind::Git => mentions::recent_mention_from_resolved(
                    &self.options.workspace,
                    &matched.display,
                ),
                MentionKind::Dir => unreachable!(),
            };
            if let Some(recent) = recent {
                self.remember_mention(recent);
            }
            self.mention = None;
        }
    }

    pub(in crate::tui) fn select_mention(&mut self, sink: &mut dyn EffectSink) -> bool {
        let Some(m) = self.mention.as_ref() else {
            return false;
        };
        let Some(matched) = m.matches.get(m.selected).cloned() else {
            return false;
        };
        let (start, end) = (m.start, m.end);
        self.apply_mention_match(start, end, &matched, sink);
        true
    }

    pub(in crate::tui) fn tab_complete_mention(&mut self, sink: &mut dyn EffectSink) -> bool {
        let Some(m) = self.mention.as_ref() else {
            return false;
        };
        if let Some(matched) = m.matches.get(m.selected).cloned() {
            let (start, end) = (m.start, m.end);
            self.apply_mention_match(start, end, &matched, sink);
            return true;
        }
        if m.loading {
            if let Some((matches, _)) = mentions::search_mentions_with_recent(
                &self.options.workspace,
                &m.query,
                &self.recent_mentions,
                None,
                m.request_id,
            ) {
                if let Some(first) = matches.first() {
                    let (start, end) = (m.start, m.end);
                    self.apply_mention_match(start, end, first, sink);
                    return true;
                }
            }
        }
        false
    }

    pub(in crate::tui) fn completion_mouse(
        &mut self,
        mouse: event::MouseEvent,
        sink: &mut dyn EffectSink,
    ) -> bool {
        let Some(layout) = self.painted_layout else {
            return false;
        };
        if !layout.completion.contains(mouse.row) || self.mention.is_none() {
            return false;
        }
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.clear_selection();
            self.last_click = None;
            self.clipboard_notice = None;
            let rel = usize::from(mouse.row - layout.completion.start);
            let total_rows = usize::from(layout.completion.len);
            if rel >= 1 {
                let item_offset = rel - 1;
                let picked = self.mention.as_ref().and_then(|m| {
                    let (visible, local_offset) = m.visible_window(total_rows);
                    visible.get(item_offset).cloned().map(|matched| {
                        (
                            m.start,
                            m.end,
                            m.scroll + local_offset + item_offset,
                            matched,
                        )
                    })
                });
                if let Some((start, end, idx, matched)) = picked {
                    if let Some(m) = self.mention.as_mut() {
                        m.selected = idx;
                    }
                    self.apply_mention_match(start, end, &matched, sink);
                }
            }
        }
        true
    }
}
