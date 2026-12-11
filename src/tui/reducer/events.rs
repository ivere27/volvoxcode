use super::{Activity, EffectSink, PendingToolApproval, State, SubagentView};
use crate::{
    agent::OutputStream,
    rpc::{client::RpcRequest, pb},
    tui::{
        markdown::Face,
        transcript::clip,
        ui::{
            overlay::Overlay,
            simple_menu::{PickerAction, SimpleMenu, SimpleMenuItem},
        },
        worker::{stream::join_part_texts, Command, RpcTag, TurnFinished},
    },
};
use serde_json::{json, Value};
use std::time::Instant;

fn parse_call_id(call_id: &str) -> (usize, usize) {
    if let Some(rest) = call_id.strip_prefix('s') {
        if let Some((s, c)) = rest.split_once("_c") {
            if let (Ok(step), Ok(idx)) = (s.parse::<usize>(), c.parse::<usize>()) {
                return (step, idx);
            }
        }
    }
    (0, 0)
}

impl State {
    pub(in crate::tui) fn respond_tool_approval(
        &mut self,
        approved: bool,
        sink: &mut dyn EffectSink,
    ) -> bool {
        self.respond_tool_approval_inner(approved, false, sink)
    }

    pub(in crate::tui) fn respond_tool_approval_always(
        &mut self,
        sink: &mut dyn EffectSink,
    ) -> bool {
        if !self
            .turn
            .tool_approvals
            .front()
            .is_some_and(|a| !a.shell_allow_prefixes.is_empty())
        {
            return false;
        }
        self.respond_tool_approval_inner(true, true, sink)
    }

    fn respond_tool_approval_inner(
        &mut self,
        approved: bool,
        always_allow_shell: bool,
        sink: &mut dyn EffectSink,
    ) -> bool {
        if self.turn.active.is_none() {
            self.turn.tool_approvals.clear();
            return false;
        }
        let Some(approval) = self.turn.tool_approvals.pop_front() else {
            return false;
        };
        let remember_shell_allow = if approved && always_allow_shell {
            let prefixes = approval.shell_allow_prefixes;
            let mut added = Vec::new();
            for prefix in &prefixes {
                if !self
                    .session
                    .options
                    .policy
                    .approval
                    .shell_rules
                    .allow
                    .iter()
                    .any(|existing| existing == prefix)
                {
                    self.session
                        .options
                        .policy
                        .approval
                        .shell_rules
                        .allow
                        .push(prefix.clone());
                    added.push(prefix.clone());
                }
            }
            if !added.is_empty() {
                if let Some(data) = &self.session.preferences {
                    if let Err(e) = data
                        .set_shell_rules(self.session.options.policy.approval.shell_rules.clone())
                    {
                        self.log_error(&format!("Shell allow rule could not be saved: {e}"));
                    }
                }
                for queued in &mut self.turn.tool_approvals {
                    queued
                        .shell_allow_prefixes
                        .retain(|p| !added.iter().any(|a| a == p));
                }
                let joined = added.join(", ");
                if approval.call_count > 1 {
                    self.log(&format!(
                        "Always allowed shell: {joined} (approved batch of {} tools once).",
                        approval.call_count
                    ));
                } else {
                    self.log(&format!("Always allowed shell: {joined}."));
                }
            }
            prefixes
        } else {
            Vec::new()
        };
        self.turn.answered_approvals.insert(approval.id.clone());
        self.tool_blocks
            .on_approval_resolved(&approval.id, approved);
        self.activity = if let Some(next) = self.turn.tool_approvals.front() {
            Activity::AwaitingApproval {
                has_always: !next.shell_allow_prefixes.is_empty(),
            }
        } else if approved {
            Activity::Working
        } else {
            Activity::Thinking(None)
        };
        self.send(
            sink,
            Command::rpc(
                RpcTag::FireAndForget,
                RpcRequest::Respond(pb::RespondInteractionRequest {
                    interaction_id: approval.id,
                    actor: Some(pb::InputOrigin {
                        channel_id: "tui:local".into(),
                        actor_id: "owner".into(),
                        actor_name: "Owner".into(),
                        external_message_id: None,
                    }),
                    decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                        pb::ToolApprovalDecision {
                            action: if approved {
                                pb::ApprovalAction::AllowOnce as i32
                            } else {
                                pb::ApprovalAction::Deny as i32
                            },
                            remember_shell_allow,
                            ..Default::default()
                        },
                    )),
                }),
            ),
        );
        true
    }

    pub(super) fn handle_finished(&mut self, finished: TurnFinished) {
        if !finished.conversation_id.is_empty() {
            self.session.conversation_id = Some(finished.conversation_id);
        }
        let pending = self.session.pending_temporary.take();
        self.session.conversation_temporary = finished
            .temporary
            .or(pending)
            .or(self.session.conversation_temporary);
        self.turn.active = None;
        self.clear_in_flight_turn();
        self.seal_active_tool_block(true);
        self.activity = Activity::Finished(if finished.state.is_empty() {
            "finished".into()
        } else {
            finished.state
        });
        if !finished.final_response.is_empty() {
            if finished.final_response != self.turn.last_response {
                self.log_markdown(&finished.final_response);
            }
            self.turn.copy_response = finished.final_response;
        }
        if let Some(error) = &finished.error {
            self.log_error(&format!("! {error}"));
        }
        let changed = finished.files_changed.len();
        let elapsed = format!("{:.1}s", self.turn.started.elapsed().as_secs_f64());
        let files_label = format!("{changed} file(s) changed");
        let phase_face = if self.activity.is_completed() {
            Face::HIGHLIGHT_BOLD
        } else {
            Face::DANGER_BOLD
        };
        let files_face = if changed > 0 {
            Face::HIGHLIGHT_BOLD
        } else {
            Face::MUTED
        };
        let phase_copy = self.activity.label().into_owned();
        if self.debug.level > 0 {
            let err_str = match &finished.error {
                Some(e) => format!(" · error={e}"),
                None => String::new(),
            };
            self.write_debug_log(
                "job_finished",
                &format!("state={phase_copy} · elapsed={elapsed} · {files_label}{err_str}"),
            );
        }
        self.log_spans(
            &format!("\n  {phase_copy} · {elapsed} · {files_label}"),
            vec![
                ("\n  ".into(), Face::MUTED),
                (phase_copy, phase_face),
                (" · ".into(), Face::MUTED),
                (elapsed, Face::ACCENT),
                (" · ".into(), Face::MUTED),
                (files_label, files_face),
            ],
        );
        if !self.activity.is_completed() {
            self.log("Send a follow-up to continue from the recorded state.");
        }
    }

    pub(super) fn handle_session_event(&mut self, event: pb::SessionEvent) {
        let Some(payload) = event.payload else {
            return;
        };
        match payload {
            pb::session_event::Payload::StageUpdate(s) => {
                self.handle_stage_update(&s.stage, &s.detail);
            }
            pb::session_event::Payload::ThoughtDelta(d) => {
                if !d.text.is_empty() {
                    self.activity = Activity::Thinking(None);
                    self.tool_blocks.on_thought_delta(
                        d.step.max(1) as usize,
                        d.block_index as usize,
                        &d.text,
                        self.layout.inspector.follow,
                    );
                }
            }
            pb::session_event::Payload::ThoughtRedacted(d) => {
                self.activity = Activity::Thinking(None);
                self.tool_blocks.on_thought_redacted(
                    d.step.max(1) as usize,
                    d.block_index as usize,
                    d.bytes as usize,
                    self.layout.inspector.follow,
                );
            }
            pb::session_event::Payload::TextDelta(d) => {
                let was_empty = self.turn.stream.is_empty();
                if !d.text.is_empty() {
                    self.turn.thinking_preview.clear();
                    self.tool_blocks.finish_active_thought(None);
                }
                self.turn.out_chars += d.text.chars().count();
                if self.turn.stream.len() + d.text.len() <= 512 * 1024 {
                    self.turn.stream.push_str(&d.text);
                }
                if self.debug.level >= 1 && !d.text.is_empty() {
                    if was_empty {
                        self.log_debug("stream", "receiving response stream");
                    }
                    self.activity = Activity::Streaming(self.turn.out_chars);
                }
            }
            pb::session_event::Payload::RunChanged(r) => {
                if let Some(u) = r.usage {
                    self.turn.in_tokens = self.turn.in_tokens.saturating_add(u.input_tokens);
                    self.turn.out_tokens = self.turn.out_tokens.saturating_add(u.output_tokens);
                    if let Some(rt) = u.reasoning_tokens.filter(|&v| v > 0) {
                        self.tool_blocks.finish_active_thought(Some(rt));
                    }
                }
            }
            pb::session_event::Payload::ItemAdded(item) => self.handle_timeline_item(item),
            pb::session_event::Payload::InteractionRequested(ix) => {
                self.handle_interaction_requested(ix);
            }
            pb::session_event::Payload::InteractionResolved(ix) => {
                self.handle_interaction_resolved(ix);
            }
            pb::session_event::Payload::ToolStarted(t) => self.handle_tool_started(t),
            pb::session_event::Payload::ToolOutputDelta(d) => {
                let (step, index) = self
                    .turn
                    .call_meta
                    .get(&d.call_id)
                    .map(|(s, i, _)| (*s, *i))
                    .unwrap_or_else(|| parse_call_id(&d.call_id));
                let stream = match d.stream.as_str() {
                    "stderr" => OutputStream::Stderr,
                    _ => OutputStream::Stdout,
                };
                self.tool_blocks
                    .on_tool_output_chunk(step, index, stream, &d.text);
            }
            pb::session_event::Payload::ToolFinished(t) => self.handle_tool_finished(t),
            pb::session_event::Payload::SubagentProgress(p) => self.handle_subagent_progress(p),
            pb::session_event::Payload::SessionUpdated(_)
            | pb::session_event::Payload::GapNotice(_) => {}
        }
    }

    fn handle_timeline_item(&mut self, item: pb::TimelineItem) {
        match item.body {
            Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                if let Some(model) = a.model.filter(|m| !m.is_empty()) {
                    self.turn.active_model = Some(model);
                }
                let text = join_part_texts(&a.parts);
                if !text.is_empty() {
                    self.handle_model_response(&text, 1);
                }
            }
            Some(pb::timeline_item::Body::UserMessage(u)) => {
                let channel = u
                    .origin
                    .as_ref()
                    .map(|o| o.channel_id.as_str())
                    .unwrap_or("");
                if !channel.is_empty()
                    && !channel.starts_with("tui:")
                    && !channel.starts_with("cli:")
                {
                    let actor = u
                        .origin
                        .as_ref()
                        .map(|o| o.actor_name.as_str())
                        .unwrap_or("");
                    let text = join_part_texts(&u.parts);
                    if !text.is_empty() {
                        let who = if actor.is_empty() {
                            format!("[via {channel}]")
                        } else {
                            format!("[via {channel} · {actor}]")
                        };
                        self.log_spans(
                            &format!("\n{who} {text}"),
                            vec![(format!("\n{who} "), Face::ACCENT_BOLD), (text, Face::TEXT)],
                        );
                    }
                }
            }
            Some(pb::timeline_item::Body::ToolExecution(exec)) => {
                if self.tool_blocks.attach_timeline_item(item.id, &exec) {
                    self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
                }
            }
            Some(pb::timeline_item::Body::SystemNotice(n)) if !n.message.is_empty() => {
                self.log_warning(&n.message);
            }
            _ => {}
        }
    }

    fn handle_stage_update(&mut self, stage: &str, detail: &str) {
        match stage {
            "thinking" => {
                let label = detail
                    .split_once(" thinking ")
                    .map_or(detail, |(_, rest)| {
                        &detail[detail.len() - rest.len() - "thinking ".len()..]
                    })
                    .trim();
                self.activity = if label.is_empty() {
                    Activity::Thinking(None)
                } else {
                    Activity::Thinking(Some(label.to_owned()))
                };
                if self.turn.stream.is_empty() && !detail.is_empty() {
                    self.turn.thinking_preview = detail.to_owned();
                }
                if self.debug.level >= 1 {
                    self.log_debug(stage, detail);
                }
            }
            "generating" => {
                self.turn.thinking_preview.clear();
                self.activity = Activity::Answering;
                if self.debug.level >= 1 {
                    self.log_debug(stage, detail);
                }
            }
            "browser_warning" => {
                if !detail.is_empty() {
                    self.log_warning(detail);
                }
            }
            _ => {
                if self.debug.level >= 1 {
                    let mapped = match stage {
                        "acquiring_tab" => "tab:open",
                        "checking_tab" => "tab:check",
                        "navigating_tab" => "tab:nav",
                        "reloading_tab" => "tab:reload",
                        "selecting_model" => "set model",
                        "uploading" => "uploading",
                        "prompt_prepared" => "prompting",
                        "submitting" => "submitting",
                        "waiting_stream" => "waiting",
                        "cache_hit" => "cache hit",
                        "session_fallback" => "new tab",
                        other => other,
                    };
                    self.activity = Activity::Stage(mapped.into());
                    self.log_debug(stage, detail);
                }
            }
        }
    }

    fn handle_model_response(&mut self, response: &str, step: usize) {
        self.turn.stream.clear();
        self.turn.thinking_preview.clear();
        self.tool_blocks.finish_active_thought(None);
        let parse_res = crate::tools::codec::parse(response);
        if self.debug.level >= 2 {
            let call_count = parse_res
                .as_ref()
                .map(|(calls, _)| calls.len())
                .unwrap_or(0);
            self.log_debug(
                "response",
                &format!(
                    "step {step} completed · {}c · {call_count} tool call(s)",
                    response.chars().count()
                ),
            );
            if call_count > 0 || parse_res.is_err() || response.contains("\"tool_calls\"") {
                self.log_debug_block("response_raw", "", response);
            }
        }
        if let Ok((_, prose)) = parse_res {
            if !prose.is_empty() {
                self.log_markdown(&format!("\n{prose}"));
                self.turn.copy_response = crate::tools::codec::visible_prose(response);
            }
        }
        self.turn.last_response = response.into();
    }

    fn handle_interaction_requested(&mut self, ix: pb::Interaction) {
        match ix.prompt {
            Some(pb::interaction::Prompt::UserQuestion(prompt)) => {
                let interaction_id = ix.id;
                let items: Vec<_> = prompt
                    .options
                    .into_iter()
                    .map(|opt| {
                        let desc = if opt.description.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", clip(&opt.description, 56))
                        };
                        SimpleMenuItem {
                            label: format!("{}{desc}", opt.label),
                            value: PickerAction::UserQuestionOption {
                                interaction_id: interaction_id.clone(),
                                option_id: opt.id,
                                label: opt.label,
                            },
                        }
                    })
                    .collect();
                if items.is_empty() {
                    self.log(&format!("Agent asks: {}", prompt.question));
                } else {
                    self.overlay = Some(Overlay::Picker(SimpleMenu::new(
                        format!("Question: {}", clip(&prompt.question, 72)),
                        items,
                        0,
                    )));
                }
            }
            Some(pb::interaction::Prompt::ToolApproval(p)) => {
                let approval_id = ix.id;
                if approval_id.is_empty()
                    || self.turn.answered_approvals.contains(&approval_id)
                    || self
                        .turn
                        .tool_approvals
                        .iter()
                        .any(|item| item.id == approval_id)
                {
                    return;
                }
                let step = p
                    .calls
                    .first()
                    .map(|c| parse_call_id(&c.call_id).0)
                    .unwrap_or(0);
                let call_indices: Vec<usize> = p
                    .calls
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let (_, idx) = parse_call_id(&c.call_id);
                        if c.call_id.starts_with('s') {
                            idx
                        } else {
                            i
                        }
                    })
                    .collect();
                let source = p.source_label.filter(|s| !s.trim().is_empty());
                let calls: Vec<Value> = p
                    .calls
                    .iter()
                    .map(|c| {
                        json!({
                            "tool": c.tool_name,
                            "args": serde_json::from_str::<Value>(&c.args_json)
                                .unwrap_or_else(|_| json!({}))
                        })
                    })
                    .collect();
                let shell_allow_prefixes =
                    crate::agent::sandbox::shell_parse::extract_rememberable_shell_prefixes_from_json(
                        &calls,
                        &self.session.options.policy.approval.shell_rules,
                    );
                self.turn.tool_approvals.push_back(PendingToolApproval {
                    id: approval_id.clone(),
                    step,
                    source: source.clone(),
                    call_count: calls.len(),
                    shell_allow_prefixes,
                });
                self.tool_blocks.on_approval_requested(
                    approval_id,
                    step,
                    &calls,
                    &call_indices,
                    source,
                    self.layout.inspector.follow,
                );
                self.activity = Activity::AwaitingApproval {
                    has_always: self
                        .turn
                        .tool_approvals
                        .front()
                        .is_some_and(|a| !a.shell_allow_prefixes.is_empty()),
                };
                if self.debug.level >= 1 {
                    self.log_debug(
                        "approval",
                        &format!("waiting Y/N for {} tool(s) at step {step}", calls.len()),
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_interaction_resolved(&mut self, ix: pb::Interaction) {
        let approved = match ix.resolution.and_then(|r| r.decision) {
            Some(pb::interaction_resolution::Decision::ToolApproval(d)) => matches!(
                pb::ApprovalAction::try_from(d.action),
                Ok(pb::ApprovalAction::AllowOnce)
                    | Ok(pb::ApprovalAction::AllowSession)
                    | Ok(pb::ApprovalAction::AllowWorkspace)
            ),
            _ => true,
        };
        if let Some(idx) = self
            .turn
            .tool_approvals
            .iter()
            .position(|item| item.id == ix.id)
        {
            self.turn.tool_approvals.remove(idx);
        }
        self.tool_blocks.on_approval_resolved(&ix.id, approved);
        if !self.turn.answered_approvals.remove(&ix.id)
            && self.turn.active.is_some()
            && self.turn.tool_approvals.is_empty()
        {
            self.activity = if approved {
                Activity::Working
            } else {
                Activity::Thinking(None)
            };
        }
    }

    fn handle_tool_started(&mut self, t: pb::ToolStarted) {
        let (parsed_step, index) = parse_call_id(&t.call_id);
        let step = if t.step > 0 {
            t.step as usize
        } else {
            parsed_step
        };
        let tool = if t.tool_name.is_empty() {
            "tool".to_owned()
        } else {
            t.tool_name
        };
        if !t.call_id.is_empty() {
            self.turn
                .call_meta
                .insert(t.call_id, (step, index, tool.clone()));
        }
        self.activity = if self.debug.level >= 1 {
            Activity::Tool(tool.clone())
        } else {
            Activity::Working
        };
        let args: Value = serde_json::from_str(&t.args_json).unwrap_or_else(|_| json!({}));
        self.tool_blocks.on_tool_started(
            step,
            index,
            tool.clone(),
            args.clone(),
            self.layout.inspector.follow,
        );
        if self.debug.level >= 2 {
            let pretty_args =
                serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());
            self.log_debug_block("tool_args", &tool, &pretty_args);
        }
    }

    fn handle_tool_finished(&mut self, t: pb::ToolFinished) {
        let (step, index, tool) =
            self.turn
                .call_meta
                .get(&t.call_id)
                .cloned()
                .unwrap_or_else(|| {
                    let (s, i) = parse_call_id(&t.call_id);
                    (s, i, "tool".to_owned())
                });
        self.tool_blocks.on_tool_finished(
            step,
            index,
            &tool,
            t.ok,
            t.output.clone(),
            t.output_truncated,
            t.elapsed_ms,
        );
        if self.debug.level >= 2 {
            let header = format!(
                "{tool} · {} · {}ms",
                if t.ok { "ok" } else { "err" },
                t.elapsed_ms
            );
            if t.output.is_empty() {
                self.log_debug("tool_done", &header);
            } else {
                const DEBUG_TOOL_OUTPUT_MAX_CHARS: usize = 1_000;
                let preview = match t.output.char_indices().nth(DEBUG_TOOL_OUTPUT_MAX_CHARS) {
                    Some((cut, _)) => format!(
                        "{}\n… (truncated in -vv log; {} bytes total)",
                        &t.output[..cut],
                        t.output.len()
                    ),
                    None => t.output.clone(),
                };
                self.log_debug_block("tool_done", &header, &preview);
            }
        } else if self.debug.level == 1 {
            self.log_debug(
                "tool_done",
                &format!(
                    "{tool} · {} · {}ms",
                    if t.ok { "ok" } else { "err" },
                    t.elapsed_ms
                ),
            );
        }
    }

    fn handle_subagent_progress(&mut self, p: pb::SubagentProgress) {
        if p.subagent_id.is_empty() {
            return;
        }
        let label = if p.label.is_empty() {
            if p.detail.is_empty() {
                "worker".to_owned()
            } else {
                p.detail.clone()
            }
        } else {
            p.label.clone()
        };
        match p.phase.as_str() {
            "started" => {
                if self.debug.level >= 1 {
                    self.log_debug(
                        "subagent",
                        &format!("started [{label}] ({})", p.subagent_id),
                    );
                }
                self.tool_blocks.on_subagent_started(&p.subagent_id, &label);
                if let Some(existing) = self
                    .turn
                    .subagents
                    .iter_mut()
                    .find(|s| s.id == p.subagent_id)
                {
                    existing.label = label;
                    existing.phase = "starting".into();
                    existing.detail.clear();
                } else {
                    self.turn.subagents.push(SubagentView {
                        id: p.subagent_id,
                        label,
                        phase: "starting".into(),
                        detail: String::new(),
                        started: Instant::now(),
                    });
                }
            }
            "completed" | "failed" => {
                let ok = p.phase == "completed";
                self.tool_blocks.on_subagent_finished(&p.subagent_id, ok, 0);
                if self.debug.level >= 1 {
                    self.log_debug(
                        "subagent",
                        &format!(
                            "finished [{label}] · {} · 0ms",
                            if ok { "ok" } else { "err" }
                        ),
                    );
                }
                self.turn.subagents.retain(|s| s.id != p.subagent_id);
            }
            _ => {
                if self.debug.level >= 2 {
                    self.log_debug(
                        "subagent",
                        &format!("[{label}] {} · {}", p.phase, clip(&p.detail, 120)),
                    );
                }
                self.tool_blocks
                    .on_subagent_progress(&p.subagent_id, &p.phase, &p.detail);
                if let Some(sub) = self
                    .turn
                    .subagents
                    .iter_mut()
                    .find(|s| s.id == p.subagent_id)
                {
                    sub.phase = p.phase;
                    sub.detail = p.detail;
                } else {
                    self.turn.subagents.push(SubagentView {
                        id: p.subagent_id,
                        label,
                        phase: p.phase,
                        detail: p.detail,
                        started: Instant::now(),
                    });
                }
            }
        }
    }
}
