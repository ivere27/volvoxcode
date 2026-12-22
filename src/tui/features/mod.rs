//! Vertical feature slices and `CommandSpec` single-source-of-truth registry.
//!
//! Each slash command lives in its own feature file alongside its overlay,
//! RPC emission, and response handling. `REGISTRY` is the sole authority for
//! `/help`, Tab completion (commands, aliases, and subcommands), and dispatch.
pub(in crate::tui) mod account;
pub(in crate::tui) mod inspector;
pub(in crate::tui) mod mode;
pub(in crate::tui) mod models;
pub(in crate::tui) mod policy;
pub(in crate::tui) mod provider;
pub(in crate::tui) mod resume;
pub(in crate::tui) mod session;
pub(in crate::tui) mod status;
pub(in crate::tui) mod subagent;
pub(in crate::tui) mod theme;
pub(in crate::tui) mod thoughts;
pub(in crate::tui) mod workspace;

use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        editor::Editor,
        reducer::{Activity, EffectSink, State},
        ui::simple_menu::PickerAction,
        worker::{Command, RpcTag},
    },
};
use std::time::Instant;

/// Single source of truth for a slash command: display name, aliases, `/help`
/// summary, subcommand completion table, and execution entry point.
pub(in crate::tui) struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub subcommands: &'static [&'static str],
    /// Executes the command; returns `true` if the TUI should exit immediately.
    pub run: fn(&mut State, &str, &mut dyn EffectSink) -> bool,
}

impl CommandSpec {
    pub(in crate::tui) fn matches_command(&self, cmd: &str) -> bool {
        self.name == cmd || self.aliases.contains(&cmd)
    }
}

/// Ordered command registry used by `/help`, Tab completion, and `State::submit`.
pub(in crate::tui) const REGISTRY: &[CommandSpec] = &[
    session::SPEC_HELP,
    mode::SPEC_MODE,
    mode::SPEC_TEMP,
    session::SPEC_COPY,
    provider::SPEC,
    account::SPEC,
    models::SPEC,
    status::SPEC_USAGE,
    status::SPEC_CACHE,
    status::SPEC_STATUS,
    theme::SPEC,
    inspector::SPEC,
    thoughts::SPEC,
    status::SPEC_BROWSER,
    resume::SPEC,
    workspace::SPEC,
    session::SPEC_NEW,
    session::SPEC_CLEAR,
    policy::SPEC_PERMISSIONS,
    policy::SPEC_SANDBOX,
    subagent::SPEC,
    mode::SPEC_PACE,
    mode::SPEC_PROMPTS,
    mode::SPEC_SNIPPETS,
    mode::SPEC_DEBUG,
    session::SPEC_EXIT,
];

pub(in crate::tui) struct Completion {
    pub start: usize,
    pub end: usize,
    pub values: Vec<String>,
}

pub(in crate::tui) struct CompletionCycle {
    pub start: usize,
    pub end: usize,
    pub values: Vec<String>,
    pub index: usize,
    pub expected_text: String,
    pub expected_cursor: usize,
}

/// Computes slash-command or subcommand completions directly from `REGISTRY`.
pub(in crate::tui) fn complete(
    editor: &Editor,
    _workspace: &std::path::Path,
) -> Option<Completion> {
    if editor.is_literal_before_cursor() {
        return None;
    }
    let prefix = &editor.text[..editor.cursor];
    if !prefix.starts_with('/') {
        return None;
    }
    if !prefix.contains(char::is_whitespace) {
        // Match canonical command names first to keep single-letter prefixes collision-free
        // (e.g. `/w` -> `/workspace `), and fall back to aliases when no canonical command matches
        // (e.g. `/ws`, `/cot`, `/q`, `/quit`).
        let mut values: Vec<String> = REGISTRY
            .iter()
            .filter(|spec| spec.name.starts_with(prefix))
            .map(|spec| format!("{} ", spec.name))
            .collect();
        if values.is_empty() {
            values = REGISTRY
                .iter()
                .flat_map(|spec| spec.aliases.iter())
                .filter(|alias| alias.starts_with(prefix))
                .map(|alias| format!("{alias} "))
                .collect();
        }
        return Some(Completion {
            start: 0,
            end: editor.cursor,
            values,
        });
    }
    if let Some(ws) = prefix.find(char::is_whitespace) {
        let cmd = &prefix[..ws];
        let after_ws = &prefix[ws..];
        let trimmed_len = after_ws.len() - after_ws.trim_start().len();
        let sub_start = ws + trimmed_len;
        let sub_prefix = &prefix[sub_start..];
        if !sub_prefix.contains(char::is_whitespace) && !sub_prefix.starts_with('@') {
            if let Some(spec) = REGISTRY.iter().find(|spec| spec.matches_command(cmd)) {
                let values: Vec<String> = spec
                    .subcommands
                    .iter()
                    .filter(|s| s.starts_with(sub_prefix))
                    .map(|s| format!("{s} "))
                    .collect();
                if !values.is_empty() {
                    return Some(Completion {
                        start: sub_start,
                        end: editor.cursor,
                        values,
                    });
                }
            }
        }
    }
    None
}

impl State {
    pub(in crate::tui) fn tab_complete_command(&mut self) {
        if let Some(cycle) = &mut self.composer.completion_cycle {
            if self.composer.editor.text == cycle.expected_text
                && self.composer.editor.cursor == cycle.expected_cursor
                && !cycle.values.is_empty()
            {
                cycle.index = (cycle.index + 1) % cycle.values.len();
                let value = cycle.values[cycle.index].clone();
                self.composer.editor.replace(cycle.start..cycle.end, &value);
                cycle.end = self.composer.editor.cursor;
                cycle.expected_text = self.composer.editor.text.clone();
                cycle.expected_cursor = self.composer.editor.cursor;
                return;
            }
        }
        self.composer.completion_cycle = None;
        if let Some(c) = complete(&self.composer.editor, &self.session.options.workspace) {
            if let Some(value) = c.values.first().cloned() {
                self.composer.editor.replace(c.start..c.end, &value);
                if c.values.len() > 1 {
                    self.composer.completion_cycle = Some(CompletionCycle {
                        start: c.start,
                        end: self.composer.editor.cursor,
                        values: c.values,
                        index: 0,
                        expected_text: self.composer.editor.text.clone(),
                        expected_cursor: self.composer.editor.cursor,
                    });
                }
            }
        }
    }

    pub(in crate::tui) fn execute_picker_action(
        &mut self,
        action: PickerAction,
        sink: &mut dyn EffectSink,
    ) {
        match action {
            PickerAction::Mode { agent, yolo } => self.set_agent_mode(agent, yolo, sink),
            PickerAction::Temporary(temporary) => self.set_temporary(temporary),
            PickerAction::SandboxPreset(policy) => self.apply_policy(*policy, sink),
            PickerAction::Pace(pace) => self.apply_pace(pace, sink),
            PickerAction::Debug(level) => self.set_debug_level(level),
            PickerAction::Workspace {
                id,
                name,
                root_path,
                profile_id,
            } => self.select_workspace(id, name, root_path, profile_id, sink),
            PickerAction::UserQuestionOption {
                interaction_id,
                option_id,
                label,
            } => {
                self.send(
                    sink,
                    Command::rpc(
                        RpcTag::FireAndForget,
                        RpcRequest::Respond(pb::RespondInteractionRequest {
                            interaction_id,
                            actor: Some(pb::InputOrigin {
                                channel_id: "tui:local".into(),
                                actor_id: "owner".into(),
                                actor_name: "Owner".into(),
                                external_message_id: None,
                            }),
                            decision: Some(
                                pb::respond_interaction_request::Decision::UserQuestion(
                                    pb::UserQuestionAnswer {
                                        selected_option_ids: vec![option_id],
                                        free_text: None,
                                    },
                                ),
                            ),
                        }),
                    ),
                );
                self.log(&format!("Answered: {label}"));
            }
            PickerAction::AddAccountProvider {
                provider_id,
                provider_name,
            } => self.open_account_add_prompt(&provider_id, &provider_name),
            PickerAction::LoginWebProvider {
                account_id,
                provider_id,
                provider_name,
            } => {
                if let Some(account_id) = account_id {
                    if account_id != self.session.options.account {
                        self.switch_provider_with_sink(
                            &account_id,
                            &provider_id,
                            &provider_name,
                            Some(sink),
                        );
                    }
                    self.send(sink, Command::OpenAccountLogin { account_id });
                } else {
                    self.begin_provider_setup(&provider_id, &provider_name, true, sink);
                }
            }
        }
    }

    pub(in crate::tui) fn submit(&mut self, sink: &mut dyn EffectSink) -> bool {
        let draft = self.composer.editor.draft();
        let input = draft.text.trim();
        if input.is_empty() {
            return false;
        }
        let command_start = draft.text.len() - draft.text.trim_start().len();
        if input.starts_with('/') && !draft.is_block_at(command_start) {
            if !matches!(input, "/exit" | "/quit") {
                self.remember_draft(&draft);
            }
            let (command, arg) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
            let arg = arg.trim();
            self.composer.editor.set(String::new());
            self.composer.completion = None;
            self.composer.completion_cycle = None;
            self.clear_mention();
            if let Some(spec) = REGISTRY.iter().find(|s| s.matches_command(command)) {
                return (spec.run)(self, arg, sink);
            }
            self.log_error("Unknown command. Type /help or press Tab to complete a command.");
            return false;
        }
        if self.turn.pending.is_some() || self.activity.is_loading() || self.activity.is_deleting()
        {
            self.log("Waiting for the current submission. Your draft is kept.");
            return false;
        }
        if self.turn.active.is_none() && !self.has_provider() {
            self.log_no_provider_guide(true);
            return false;
        }
        if self.turn.active.is_none() && self.human_required() {
            if self.login_in_progress() {
                self.log("Waiting for sign-in and model setup. Your draft is kept.");
            } else {
                let auth_required = self
                    .account()
                    .is_some_and(|account| account.state == "auth_required");
                self.log_human_action_guide(auth_required, None, true);
            }
            return false;
        }
        // Stage 1: Refresh catalog if stale and run #[snippet] macro expansion (and collect #[skill] blocks).
        self.reload_hash_catalog_if_stale();
        let (macro_out, skill_summary) = {
            let catalog = self
                .composer
                .hash
                .catalog
                .as_ref()
                .expect("hash catalog loaded");
            (
                crate::tui::skills::preprocess_prompt(
                    &draft.text,
                    catalog,
                    &draft.literal_ranges(),
                ),
                crate::tui::skills::format_skill_metadata_summary(catalog),
            )
        };

        // Stage 2: Resolve @[...] attachments, including macros like @[git:staged+] expanded from snippets.
        let mut prepared = match crate::input::prepare_with_literals(
            &macro_out.text,
            &self.session.options.workspace,
            &self.composer.files,
            &macro_out.literal_ranges,
        ) {
            Ok(p) => p,
            Err(e) => {
                self.error(&e.to_string());
                return false;
            }
        };

        // Stage 3: Assemble final model payload ([AVAILABLE_SKILLS] + resolved prompt + [SKILL] blocks).
        let mut payload = String::new();
        if !skill_summary.is_empty() {
            payload.push_str(&skill_summary);
            payload.push_str("\n\n");
        }
        payload.push_str(&prepared.text);
        if !macro_out.skill_blocks.is_empty() {
            payload.push_str("\n\n");
            payload.push_str(&macro_out.skill_blocks.join("\n\n"));
        }
        prepared.text = payload;
        let source_promotions =
            crate::tui::skills::map_promotions_to_source(&prepared.promotions, &macro_out);
        let mut all_warnings = macro_out.warnings;
        all_warnings.extend(prepared.warnings);
        prepared.warnings = all_warnings;

        // Transcript shows expanded snippets (and promoted @[mentions]), keeping skill headers/blocks hidden.
        // Input history keeps the raw #[snippet] draft while promoting directly typed bare @targets.
        let mut history_draft = draft;
        history_draft.apply_promotions(&source_promotions);
        self.log_prompt_with_literals(&prepared.display_text, prepared.display_literals);
        for warning in &prepared.warnings {
            self.log_warning(warning);
        }
        for display in &prepared.resolved_mentions {
            if let Some(recent) = super::mentions::recent_mention_from_resolved(
                &self.session.options.workspace,
                display,
            ) {
                self.remember_mention(recent);
            }
        }
        for name in &macro_out.used_entries {
            self.remember_hash_entry(name);
        }
        self.remember_draft(&history_draft);
        self.reset_scroll();
        self.clear_selection();
        self.turn.pending = Some((history_draft, std::mem::take(&mut self.composer.files)));
        self.composer.editor.set(String::new());
        self.composer.completion = None;
        self.clear_mention();
        let policy = self.session.options.effective_policy();
        let has_remote = prepared
            .attachments
            .iter()
            .any(crate::input::AttachmentSource::is_remote);
        let upload_seq = self.turn.next_upload_seq();
        let command = if let Some(id) = &self.turn.active {
            self.turn.fetching_steer = has_remote;
            Command::Steer {
                id: id.clone(),
                message: prepared.text,
                attachments: prepared.attachments,
                account: self.session.options.account.clone(),
                policy,
                seq: upload_seq,
            }
        } else {
            self.turn.fetching_steer = false;
            self.activity = if prepared.attachments.is_empty() {
                Activity::Starting
            } else if has_remote {
                Activity::Fetching
            } else {
                Activity::Uploading
            };
            self.turn.started = Instant::now();
            if !self.session.options.temporary && self.session.conversation_temporary == Some(true)
            {
                self.session.conversation_id = None;
                self.session.conversation_temporary = None;
            }
            let request = self
                .session
                .options
                .agent_request(prepared.text, self.session.conversation_id.clone());
            self.session.pending_temporary = Some(request.is_temporary());
            Command::Start(Box::new(request), prepared.attachments, policy, upload_seq)
        };
        self.send(sink, command);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_registry_is_single_source_of_truth_for_help_aliases_and_subcommands() {
        let mut names = std::collections::HashSet::new();
        for spec in REGISTRY {
            assert!(
                names.insert(spec.name),
                "duplicate canonical command in REGISTRY: {}",
                spec.name
            );
            for alias in spec.aliases {
                assert!(names.insert(alias), "duplicate alias in REGISTRY: {alias}");
            }
        }

        let dir = std::path::Path::new(".");
        let mut e = Editor::default();

        // Newly unified subcommands previously drifted in SUBCOMMANDS:
        e.set("/sandbox h".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["help "]);
        e.set("/sandbox au".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["auto "]);
        e.set("/theme re".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["reload "]);

        // Aliases complete when no canonical name shares the prefix and inherit subcommands:
        e.set("/ws".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["/ws "]);
        e.set("/cot".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["/cot "]);
        e.set("/cot st".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["stats "]);
        e.set("/q".into());
        assert_eq!(complete(&e, dir).unwrap().values, vec!["/quit "]);
    }
}
