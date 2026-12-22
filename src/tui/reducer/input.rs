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
        if let Some(data) = &self.session.preferences {
            let history_res = data.history(
                &self.session.options.account,
                &self.session.options.workspace,
            );
            let recents_res = data.recent_mentions(&self.session.options.workspace);
            let hash_recents_res = data.recent_hash_entries(&self.session.options.workspace);
            match history_res {
                Ok(items) => self.composer.history = items,
                Err(e) => self.log(&format!("History: {e}")),
            }
            if let Ok(recents) = recents_res {
                self.composer.recent_mentions = recents;
            }
            if let Ok(hash_recents) = hash_recents_res {
                self.composer.hash.recent = hash_recents;
            }
        }
        self.composer.history_index = self.composer.history.len();
        self.composer.saved_draft.clear();
    }

    pub(in crate::tui) fn remember_mention(&mut self, mention: preferences::RecentMention) {
        if mention.display.is_empty() || self.composer.recent_mentions.first() == Some(&mention) {
            return;
        }
        preferences::push_recent_mention(&mut self.composer.recent_mentions, &mention);
        if let Some(data) = &self.session.preferences {
            if let Ok(items) = data.record_recent_mention(&self.session.options.workspace, &mention)
            {
                self.composer.recent_mentions = items;
            }
        }
    }

    pub(in crate::tui) fn remember_hash_entry(&mut self, name: &str) {
        if name.is_empty() || self.composer.hash.recent.first().map(String::as_str) == Some(name) {
            return;
        }
        preferences::push_recent_hash_entry(&mut self.composer.hash.recent, name);
        if let Some(data) = &self.session.preferences {
            if let Ok(items) = data.record_recent_hash_entry(&self.session.options.workspace, name)
            {
                self.composer.hash.recent = items;
            }
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn remember(&mut self, input: &str) {
        self.remember_draft(&Draft::plain(input.to_owned()));
    }

    pub(in crate::tui) fn remember_draft(&mut self, input: &Draft) {
        preferences::append(&mut self.composer.history, input);
        if let Some(data) = &self.session.preferences {
            match data.record(
                &self.session.options.account,
                &self.session.options.workspace,
                input,
            ) {
                Ok(items) => self.composer.history = items,
                Err(e) => self.log(&format!("History could not be saved: {e}")),
            }
        }
        self.composer.history_index = self.composer.history.len();
        self.composer.saved_draft.clear();
    }

    pub(in crate::tui) fn previous_input(&mut self) {
        if self.composer.history.is_empty() {
            return;
        }
        if self.composer.history_index == self.composer.history.len() {
            self.composer.saved_draft = self.composer.editor.draft();
        }
        self.composer.history_index = self.composer.history_index.saturating_sub(1);
        self.composer
            .editor
            .restore(self.composer.history[self.composer.history_index].clone());
        self.clear_mention();
    }

    pub(in crate::tui) fn next_input(&mut self) {
        if self.composer.history_index >= self.composer.history.len() {
            return;
        }
        self.composer.history_index += 1;
        self.composer.editor.restore(
            self.composer
                .history
                .get(self.composer.history_index)
                .cloned()
                .unwrap_or_else(|| self.composer.saved_draft.clone()),
        );
        self.clear_mention();
    }

    pub(in crate::tui) fn paste(&mut self, text: &str) {
        if !self.composer.editor.paste(text) {
            self.log("Paste exceeds the 48,000-byte input limit; your draft is unchanged. Save the text to a file and attach it with @path.");
        }
        self.composer.completion = None;
        self.clear_mention();
    }

    pub(in crate::tui) fn clear_mention(&mut self) {
        self.composer.clear_mention();
    }

    pub(in crate::tui) fn mention_loading(&self) -> bool {
        self.composer.mention_loading()
    }

    pub(in crate::tui) fn mention_panel_rows(&self) -> usize {
        if self.has_overlay() || self.is_inspector_zoom() {
            return 0;
        }
        if let Some(m) = self.composer.mention.as_ref() {
            return MentionPopup::desired_rows(m);
        }
        if let Some(q) = self.composer.hash.popup.as_ref() {
            let count = self.composer.hash.catalog.as_ref().map_or(0, |c| {
                crate::tui::skills::filter_catalog(c, &q.query, 20, &self.composer.hash.recent)
                    .len()
            });
            let body_rows = count.clamp(1, mentions::VISIBLE_MATCH_ROWS);
            return 1 + body_rows + 1;
        }
        0
    }

    pub(in crate::tui) fn hash_popup_active(&self) -> bool {
        self.composer.hash.popup.is_some()
    }

    pub(in crate::tui) fn reload_hash_catalog_if_stale(&mut self) -> bool {
        let changed = crate::tui::skills::reload_catalog_if_stale(
            &self.session.options.workspace,
            &mut self.composer.hash.catalog,
        );
        if changed {
            self.dirty |=
                crate::tui::dirty::DirtyFlags::LAYOUT | crate::tui::dirty::DirtyFlags::COMPLETION;
        }
        changed
    }

    pub(in crate::tui) fn reload_hash_catalog(&mut self) -> &crate::tui::skills::Catalog {
        let next_gen = self
            .composer
            .hash
            .catalog
            .as_ref()
            .map_or(1, |c| c.generation.saturating_add(1));
        self.composer.hash.catalog = Some(crate::tui::skills::load_catalog(
            &self.session.options.workspace,
            next_gen,
        ));
        self.dirty |=
            crate::tui::dirty::DirtyFlags::LAYOUT | crate::tui::dirty::DirtyFlags::COMPLETION;
        self.composer
            .hash
            .catalog
            .as_ref()
            .expect("hash catalog loaded")
    }

    fn selected_hash_entry(&mut self) -> Option<crate::tui::skills::CatalogEntry> {
        let q = self.composer.hash.popup.clone()?;
        self.reload_hash_catalog_if_stale();
        let catalog = self.composer.hash.catalog.as_ref()?;
        let matches =
            crate::tui::skills::filter_catalog(catalog, &q.query, 20, &self.composer.hash.recent);
        matches.get(self.composer.hash.selected).copied().cloned()
    }

    pub(in crate::tui) fn refresh_hash_popup(&mut self) {
        let literal_ranges = self.composer.editor.draft().literal_ranges();
        let Some(parsed) = crate::tui::skills::parse_hash_at_cursor(
            &self.composer.editor.text,
            self.composer.editor.cursor,
            &literal_ranges,
        ) else {
            self.composer.clear_hash_popup();
            return;
        };
        let prefix = self
            .composer
            .editor
            .text
            .get(..parsed.start)
            .unwrap_or_default();
        if self
            .composer
            .hash
            .dismissed
            .as_ref()
            .is_some_and(|(start, dismissed_prefix)| {
                *start == parsed.start && dismissed_prefix == prefix
            })
        {
            return;
        }
        self.composer.hash.dismissed = None;
        if self.composer.hash.popup.is_none() {
            if let Some(data) = &self.session.preferences {
                if let Ok(recents) = data.recent_hash_entries(&self.session.options.workspace) {
                    self.composer.hash.recent = recents;
                }
            }
        }
        self.reload_hash_catalog_if_stale();
        let matches_len = self.composer.hash.catalog.as_ref().map_or(0, |c| {
            crate::tui::skills::filter_catalog(c, &parsed.query, 20, &self.composer.hash.recent)
                .len()
        });
        self.composer.hash.selected = self
            .composer
            .hash
            .selected
            .min(matches_len.saturating_sub(1));
        self.composer.hash.popup = Some(parsed);
        self.dirty |=
            crate::tui::dirty::DirtyFlags::LAYOUT | crate::tui::dirty::DirtyFlags::COMPLETION;
    }

    pub(in crate::tui) fn dismiss_hash_popup(&mut self) {
        if let Some(q) = self.composer.hash.popup.take() {
            let prefix = self
                .composer
                .editor
                .text
                .get(..q.start)
                .unwrap_or_default()
                .to_owned();
            self.composer.hash.dismissed = Some((q.start, prefix));
            self.composer.hash.selected = 0;
            self.dirty |=
                crate::tui::dirty::DirtyFlags::LAYOUT | crate::tui::dirty::DirtyFlags::COMPLETION;
        }
    }

    pub(in crate::tui) fn move_hash_selection(&mut self, up: bool) {
        let Some(q) = self.composer.hash.popup.as_ref() else {
            return;
        };
        let len = self.composer.hash.catalog.as_ref().map_or(0, |c| {
            crate::tui::skills::filter_catalog(c, &q.query, 20, &self.composer.hash.recent).len()
        });
        if len == 0 {
            self.composer.hash.selected = 0;
            return;
        }
        if up {
            self.composer.hash.selected = self.composer.hash.selected.saturating_sub(1);
        } else {
            self.composer.hash.selected = (self.composer.hash.selected + 1).min(len - 1);
        }
        self.dirty |= crate::tui::dirty::DirtyFlags::COMPLETION;
    }

    pub(in crate::tui) fn select_hash_entry(&mut self) -> bool {
        let Some(q) = self.composer.hash.popup.clone() else {
            return false;
        };
        let Some(entry) = self.selected_hash_entry() else {
            return false;
        };
        self.remember_hash_entry(&entry.name);
        let replace_end = if self
            .composer
            .editor
            .text
            .get(q.end..)
            .is_some_and(|s| s.starts_with(']'))
        {
            q.end + 1
        } else {
            q.end
        };
        let trailing_space = !self
            .composer
            .editor
            .text
            .get(replace_end..)
            .is_some_and(|s| s.starts_with([' ', '\t']));
        let insertion = if trailing_space {
            format!("#[{}] ", entry.name)
        } else {
            format!("#[{}]", entry.name)
        };
        self.composer
            .editor
            .replace(q.start..replace_end, &insertion);
        self.composer.clear_hash_popup();
        self.dirty |= crate::tui::dirty::DirtyFlags::LAYOUT
            | crate::tui::dirty::DirtyFlags::COMPOSER
            | crate::tui::dirty::DirtyFlags::COMPLETION;
        true
    }

    pub(in crate::tui) fn create_snippet_from_hash_popup(&mut self) {
        let query = self
            .composer
            .hash
            .popup
            .as_ref()
            .map(|q| q.query.trim().to_owned())
            .filter(|q| !q.is_empty())
            .unwrap_or_else(|| "snippet".to_owned());
        let workspace = self.session.options.workspace.clone();
        let overlay =
            crate::tui::snippet_editor::SnippetEditorOverlay::new_snippet(workspace, &query);
        self.overlay = Some(crate::tui::ui::overlay::Overlay::SnippetEditor(Box::new(
            overlay,
        )));
        self.dirty |= crate::tui::dirty::DirtyFlags::OVERLAY | crate::tui::dirty::DirtyFlags::HINT;
    }

    pub(in crate::tui) fn copy_selected_hash_entry(&mut self, sink: &mut dyn EffectSink) {
        if self.composer.hash.popup.is_none() {
            return;
        }
        let Some(entry) = self.selected_hash_entry() else {
            self.log_error("No snippet/skill selected.");
            return;
        };
        self.copy_text(&entry.body, true, sink);
    }

    pub(in crate::tui) fn edit_selected_hash_entry(&mut self) {
        if self.composer.hash.popup.is_none() {
            return;
        }
        let workspace = self.session.options.workspace.clone();
        let Some(entry) = self.selected_hash_entry() else {
            self.log_error("No snippet/skill selected.");
            return;
        };
        if entry.kind == crate::tui::skills::EntryKind::Skill {
            self.log(&format!(
                "Skill '{}' is read-only; override via workspace SKILL.md ({}).",
                entry.name,
                entry.path.display()
            ));
            return;
        }
        let overlay =
            crate::tui::snippet_editor::SnippetEditorOverlay::edit_snippet(workspace, &entry);
        self.composer.hash.pending_delete = None;
        self.overlay = Some(crate::tui::ui::overlay::Overlay::SnippetEditor(Box::new(
            overlay,
        )));
        self.dirty |= crate::tui::dirty::DirtyFlags::OVERLAY | crate::tui::dirty::DirtyFlags::HINT;
    }

    pub(in crate::tui) fn delete_selected_hash_entry(&mut self) {
        if self.composer.hash.popup.is_none() {
            return;
        }
        let workspace = self.session.options.workspace.clone();
        let Some(entry) = self.selected_hash_entry() else {
            self.log_error("No snippet/skill selected.");
            return;
        };
        if entry.kind == crate::tui::skills::EntryKind::Skill {
            self.log(&format!(
                "Skill '{}' is read-only; cannot delete via # popup.",
                entry.name
            ));
            return;
        }
        let target_key = (entry.source, entry.name.clone());
        if self.composer.hash.pending_delete.as_ref() != Some(&target_key) {
            self.composer.hash.pending_delete = Some(target_key);
            self.log(&format!(
                "Press Ctrl+D again to delete snippet #[{}] ({}).",
                entry.name,
                entry.source.label()
            ));
            self.dirty |= crate::tui::dirty::DirtyFlags::COMPLETION;
            return;
        }
        self.composer.hash.pending_delete = None;
        match crate::tui::skills::delete_snippet(&workspace, entry.source, &entry.name) {
            Ok(path) => {
                self.reload_hash_catalog();
                self.log(&format!("Deleted snippet: {}", path.display()));
                self.refresh_hash_popup();
            }
            Err(e) => self.log_error(&e),
        }
    }

    pub(in crate::tui) fn refresh_mention(&mut self, sink: &mut dyn EffectSink) {
        let Some(parsed) = mentions::parse_at_cursor(&self.composer.editor) else {
            self.composer.mention = None;
            self.composer.mention_dismissed = None;
            return;
        };
        let prefix = &self.composer.editor.text[..parsed.start];
        if self
            .composer
            .mention_dismissed
            .as_ref()
            .is_some_and(|(start, dismissed_prefix)| {
                *start == parsed.start && dismissed_prefix == prefix
            })
        {
            return;
        }
        self.composer.mention_dismissed = None;
        let unchanged = self.composer.mention.as_ref().is_some_and(|m| {
            m.start == parsed.start
                && m.end == parsed.end
                && m.query == parsed.query
                && m.bracketed == parsed.bracketed
        });
        if unchanged {
            return;
        }
        let request_id = self.composer.next_mention_id;
        self.composer.next_mention_id = self.composer.next_mention_id.saturating_add(1);
        let mut popup = MentionPopup::new(&parsed, request_id, self.composer.mention.as_ref());
        if let Some(url_match) = mentions::url_mention_match(&parsed.query) {
            popup.loading = false;
            popup.matches = vec![url_match];
            popup.total = 1;
            popup.selected = 0;
            popup.scroll = 0;
            self.composer.mention = Some(popup);
            self.dirty |=
                crate::tui::dirty::DirtyFlags::LAYOUT | crate::tui::dirty::DirtyFlags::COMPLETION;
            return;
        }
        self.composer.mention = Some(popup);
        self.send(
            sink,
            Command::SearchMentions {
                id: request_id,
                workspace: self.session.options.workspace.clone(),
                query: parsed.query,
                recent: self.composer.recent_mentions.clone(),
            },
        );
    }

    pub(in crate::tui) fn dismiss_mention(&mut self) {
        if let Some(m) = self.composer.mention.take() {
            let prefix = self
                .composer
                .editor
                .text
                .get(..m.start)
                .unwrap_or_default()
                .to_owned();
            self.composer.mention_dismissed = Some((m.start, prefix));
            self.dirty |=
                crate::tui::dirty::DirtyFlags::LAYOUT | crate::tui::dirty::DirtyFlags::COMPLETION;
        }
    }

    pub(in crate::tui) fn move_mention(&mut self, up: bool) {
        if let Some(m) = self.composer.mention.as_mut() {
            m.move_selection(up);
            self.dirty |= crate::tui::dirty::DirtyFlags::COMPLETION;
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
                .composer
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
                .composer
                .editor
                .text
                .get(replace_end..)
                .is_some_and(|s| s.starts_with([' ', '\t']));
        let insertion = matched.format_insertion(trailing_space);
        self.composer.editor.replace(start..replace_end, &insertion);
        self.composer.mention_dismissed = None;
        self.dirty |= crate::tui::dirty::DirtyFlags::LAYOUT
            | crate::tui::dirty::DirtyFlags::COMPOSER
            | crate::tui::dirty::DirtyFlags::COMPLETION;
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
                    &self.session.options.workspace,
                    &matched.display,
                ),
                MentionKind::Url => None,
                MentionKind::Dir => unreachable!(),
            };
            if let Some(recent) = recent {
                self.remember_mention(recent);
            }
            self.composer.mention = None;
        }
    }

    pub(in crate::tui) fn select_mention(&mut self, sink: &mut dyn EffectSink) -> bool {
        let Some(m) = self.composer.mention.as_ref() else {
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
        let Some(m) = self.composer.mention.as_ref() else {
            return false;
        };
        if let Some(matched) = m.matches.get(m.selected).cloned() {
            let (start, end) = (m.start, m.end);
            self.apply_mention_match(start, end, &matched, sink);
            return true;
        }
        if m.loading {
            if let Some((matches, _)) = mentions::search_mentions_with_recent(
                &self.session.options.workspace,
                &m.query,
                &self.composer.recent_mentions,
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
        let Some(comp_rect) = self
            .frame
            .layout()
            .and_then(|l| l.pane(crate::tui::layout::PaneId::Completion))
        else {
            return false;
        };
        if !comp_rect.contains(mouse.column, mouse.row)
            || (self.composer.mention.is_none() && !self.hash_popup_active())
        {
            return false;
        }
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.clear_selection();
            self.frame.last_click = None;
            self.frame.clipboard_notice = None;
            match self.frame.hit_map().hit_click(mouse.column, mouse.row) {
                Some(crate::tui::hit_map::HitAction::MentionItem(idx)) => {
                    let picked = self.composer.mention.as_ref().and_then(|m| {
                        m.matches
                            .get(idx)
                            .cloned()
                            .map(|matched| (m.start, m.end, idx, matched))
                    });
                    if let Some((start, end, idx, matched)) = picked {
                        if let Some(m) = self.composer.mention.as_mut() {
                            m.selected = idx;
                        }
                        self.apply_mention_match(start, end, &matched, sink);
                        self.dirty |= crate::tui::dirty::DirtyFlags::LAYOUT
                            | crate::tui::dirty::DirtyFlags::COMPOSER
                            | crate::tui::dirty::DirtyFlags::COMPLETION;
                    }
                }
                Some(crate::tui::hit_map::HitAction::HashItem(idx)) if self.hash_popup_active() => {
                    self.composer.hash.selected = idx;
                    if self.select_hash_entry() {
                        self.dirty |= crate::tui::dirty::DirtyFlags::LAYOUT
                            | crate::tui::dirty::DirtyFlags::COMPOSER
                            | crate::tui::dirty::DirtyFlags::COMPLETION;
                    }
                }
                _ => {}
            }
        }
        true
    }
}
