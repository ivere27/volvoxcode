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
            .is_some_and(|a| a.always_allow.is_some())
        {
            return false;
        }
        self.respond_tool_approval_inner(true, true, sink)
    }

    fn respond_tool_approval_inner(
        &mut self,
        approved: bool,
        use_always_allow: bool,
        sink: &mut dyn EffectSink,
    ) -> bool {
        if self.turn.active.is_none() {
            self.turn.tool_approvals.clear();
            return false;
        }
        let Some(approval) = self.turn.tool_approvals.pop_front() else {
            return false;
        };
        let (action, grant) = if !approved {
            (pb::ApprovalAction::Deny as i32, None)
        } else if use_always_allow {
            if let Some(hint) = approval.always_allow.as_ref() {
                let grant = crate::agent::grant_from_always_allow_hint(hint);
                match pb::AlwaysAllowKind::try_from(hint.kind) {
                    Ok(pb::AlwaysAllowKind::ShellPrefix) => {
                        let mut added = Vec::new();
                        for prefix in &hint.targets {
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
                                if let Err(e) = data.set_shell_rules(
                                    self.session.options.policy.approval.shell_rules.clone(),
                                ) {
                                    self.log_error(&format!(
                                        "Shell allow rule could not be saved: {e}"
                                    ));
                                }
                            }
                            let joined = added.join(", ");
                            if approval.call_count > 1 {
                                self.log(&format!(
                                    "Always allowed shell: {joined} (approved batch of {} tools).",
                                    approval.call_count
                                ));
                            } else {
                                self.log(&format!("Always allowed shell: {joined}."));
                            }
                        }
                    }
                    Ok(pb::AlwaysAllowKind::PackSession) | Ok(pb::AlwaysAllowKind::ToolSession) => {
                        self.log(&format!("Session auto-approved: {}.", hint.label));
                    }
                    _ => {}
                }
                (pb::ApprovalAction::AllowSession as i32, grant)
            } else {
                (pb::ApprovalAction::AllowOnce as i32, None)
            }
        } else {
            (pb::ApprovalAction::AllowOnce as i32, None)
        };
        self.turn.answered_approvals.insert(approval.id.clone());
        self.tool_blocks
            .on_approval_resolved(&approval.id, approved);
        self.activity = if let Some(next) = self.turn.tool_approvals.front() {
            Activity::AwaitingApproval {
                has_always: next.always_allow.is_some(),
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
                            action,
                            grant,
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
                    if d.parent_call_id.is_none() {
                        self.activity = Activity::Thinking(None);
                    }
                    self.tool_blocks.on_thought_delta(
                        d.step.max(1) as usize,
                        d.block_index as usize,
                        &d.text,
                        d.parent_call_id.as_deref(),
                        self.layout.inspector.follow,
                    );
                }
            }
            pb::session_event::Payload::ThoughtRedacted(d) => {
                if d.parent_call_id.is_none() {
                    self.activity = Activity::Thinking(None);
                }
                self.tool_blocks.on_thought_redacted(
                    d.step.max(1) as usize,
                    d.block_index as usize,
                    d.bytes as usize,
                    d.parent_call_id.as_deref(),
                    self.layout.inspector.follow,
                );
            }
            pb::session_event::Payload::TextDelta(d) => {
                if d.step > 0 && self.turn.stream_step.is_some_and(|prev| prev != d.step) {
                    self.turn.stream.clear();
                }
                if d.step > 0 {
                    self.turn.stream_step = Some(d.step);
                }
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
                let suffix = d
                    .call_id
                    .rsplit_once('/')
                    .map_or(d.call_id.as_str(), |(_, s)| s);
                let (step, index) = self
                    .turn
                    .call_meta
                    .get(&d.call_id)
                    .map(|(s, i, _)| (*s, *i))
                    .unwrap_or_else(|| parse_call_id(suffix));
                let stream = match d.stream.as_str() {
                    "stderr" => OutputStream::Stderr,
                    _ => OutputStream::Stdout,
                };
                self.tool_blocks.on_tool_output_chunk(
                    step,
                    index,
                    &d.call_id,
                    d.parent_call_id.as_deref(),
                    stream,
                    &d.text,
                );
            }
            pb::session_event::Payload::ToolFinished(t) => self.handle_tool_finished(t),
            pb::session_event::Payload::SubagentStatus(s) => self.handle_subagent_status(s),
            pb::session_event::Payload::SessionUpdated(session) => {
                let is_active_session = self.session.conversation_id.as_deref()
                    == Some(session.id.as_str())
                    || self.turn.active.as_deref() == Some(session.id.as_str());
                // Skip applying remote SessionUpdated while a local SyncSessionPolicy RPC is
                // in-flight so stale server echoes cannot overwrite newer local policy edits.
                // Also ignore `policy_override == None` because status-only SessionUpdated events
                // (e.g. WaitingInteraction -> Running) carry `None` when inheriting workspace policy.
                if is_active_session
                    && self.session.options.agent
                    && self.session.pending_policy_syncs == 0
                {
                    if let Some(pol_pb) = session.policy_override.as_ref() {
                        let next_pol = crate::agent::sandbox::ExecutionPolicy::from_proto(pol_pb);
                        self.session.options.no_shell =
                            !next_pol.has_pack(crate::core::model::PACK_SHELL);
                        self.session.options.yolo = next_pol.is_yolo();
                        if !next_pol.is_yolo() {
                            self.session.yolo_toggle_armed = false;
                        }
                        self.session.options.policy = next_pol;
                    }
                }
            }
            pb::session_event::Payload::GapNotice(_) => {}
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
                if n.level == "info" {
                    self.log_hint(&n.message);
                } else {
                    self.log_warning(&n.message);
                }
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
                        "context_attachment" => "attach:ctx",
                        "prompt_attachment" => "attach:prompt",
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
        self.turn.stream_step = None;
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
                let step = if p.step > 0 {
                    p.step as usize
                } else {
                    p.calls
                        .first()
                        .map(|c| {
                            let suffix = c
                                .call_id
                                .rsplit_once('/')
                                .map_or(c.call_id.as_str(), |(_, s)| s);
                            parse_call_id(suffix).0
                        })
                        .unwrap_or(0)
                };
                let call_indices: Vec<usize> = p
                    .calls
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let suffix = c
                            .call_id
                            .rsplit_once('/')
                            .map_or(c.call_id.as_str(), |(_, s)| s);
                        let (_, idx) = parse_call_id(suffix);
                        if suffix.starts_with('s') {
                            idx
                        } else {
                            i
                        }
                    })
                    .collect();
                let source = p.source_label.filter(|s| !s.trim().is_empty());
                let parent_call_id = p.parent_call_id.filter(|s| !s.trim().is_empty());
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
                let always_allow = p.always_allow;
                self.turn.tool_approvals.push_back(PendingToolApproval {
                    id: approval_id.clone(),
                    step,
                    source: source.clone(),
                    call_count: calls.len(),
                    always_allow,
                });
                self.tool_blocks.on_approval_requested(
                    approval_id,
                    step,
                    &calls,
                    &call_indices,
                    source,
                    parent_call_id.as_deref(),
                    self.layout.inspector.follow,
                );
                self.activity = Activity::AwaitingApproval {
                    has_always: self
                        .turn
                        .tool_approvals
                        .front()
                        .is_some_and(|a| a.always_allow.is_some()),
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
        let resolved_by_policy = ix
            .resolution
            .as_ref()
            .and_then(|r| r.resolved_by.as_ref())
            .is_some_and(|origin| origin.channel_id == "system:policy");
        let is_allow = |act: i32| {
            matches!(
                pb::ApprovalAction::try_from(act),
                Ok(pb::ApprovalAction::AllowOnce)
                    | Ok(pb::ApprovalAction::AllowSession)
                    | Ok(pb::ApprovalAction::AllowWorkspace)
            )
        };
        let approved = match ix.resolution.and_then(|r| r.decision) {
            Some(pb::interaction_resolution::Decision::ToolApproval(d)) => {
                is_allow(d.action) || d.per_call_actions.values().copied().any(is_allow)
            }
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
        let was_local = self.turn.answered_approvals.remove(&ix.id);
        if self.turn.active.is_some() {
            if let Some(front) = self.turn.tool_approvals.front() {
                self.activity = Activity::AwaitingApproval {
                    has_always: front.always_allow.is_some(),
                };
            } else if !was_local {
                self.activity = if approved {
                    Activity::Working
                } else {
                    Activity::Thinking(None)
                };
            }
        }
        if resolved_by_policy && self.debug.level >= 1 {
            let verdict = if approved {
                "auto-approved"
            } else {
                "auto-denied"
            };
            self.log_debug(
                "approval",
                &format!("pending prompt {} {verdict} by live policy update", ix.id),
            );
        }
    }

    fn handle_tool_started(&mut self, t: pb::ToolStarted) {
        let suffix = t
            .call_id
            .rsplit_once('/')
            .map_or(t.call_id.as_str(), |(_, s)| s);
        let (parsed_step, index) = parse_call_id(suffix);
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
        let call_id = (!t.call_id.is_empty()).then(|| t.call_id.clone());
        if !t.call_id.is_empty() {
            self.turn
                .call_meta
                .insert(t.call_id, (step, index, tool.clone()));
        }
        let args: Value = serde_json::from_str(&t.args_json).unwrap_or_else(|_| json!({}));
        if let Some(pcid) = t.parent_call_id.as_deref().filter(|s| !s.is_empty()) {
            let target_brief = args
                .get("path")
                .or_else(|| args.get("command"))
                .or_else(|| args.get("pattern"))
                .or_else(|| args.get("url"))
                .or_else(|| args.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let current_tool = if target_brief.is_empty() {
                tool.clone()
            } else {
                format!("{tool} {}", clip(target_brief, 44))
            };
            if let Some(sub) = self
                .turn
                .subagents
                .iter_mut()
                .find(|s| s.parent_call_id == pcid)
            {
                sub.tool_count = sub.tool_count.saturating_add(1);
                sub.current_tool = current_tool;
                sub.current_tool_call_id = call_id.clone().unwrap_or_default();
            }
        } else {
            self.turn.stream.clear();
            self.turn.stream_step = None;
            self.activity = if self.debug.level >= 1 {
                Activity::Tool(tool.clone())
            } else {
                Activity::Working
            };
        }
        self.tool_blocks.on_tool_started_with_call_id(
            step,
            index,
            call_id,
            t.parent_call_id.as_deref(),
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
        let suffix = t
            .call_id
            .rsplit_once('/')
            .map_or(t.call_id.as_str(), |(_, s)| s);
        let (step, index, tool) =
            self.turn
                .call_meta
                .get(&t.call_id)
                .cloned()
                .unwrap_or_else(|| {
                    let (s, i) = parse_call_id(suffix);
                    (s, i, "tool".to_owned())
                });
        if let Some(pcid) = t.parent_call_id.as_deref().filter(|s| !s.is_empty()) {
            if let Some(sub) = self
                .turn
                .subagents
                .iter_mut()
                .find(|s| s.parent_call_id == pcid)
            {
                if sub.current_tool_call_id == t.call_id {
                    sub.current_tool.clear();
                    sub.current_tool_call_id.clear();
                }
            }
        }
        self.tool_blocks.on_tool_finished(
            step,
            index,
            &t.call_id,
            t.parent_call_id.as_deref(),
            &tool,
            t.ok,
            t.output.clone(),
            t.output_truncated,
            t.elapsed_ms,
            t.summary,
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

    fn handle_subagent_status(&mut self, s: pb::SubagentStatus) {
        if s.subagent_id.is_empty() && s.parent_call_id.is_empty() {
            return;
        }
        self.tool_blocks.on_subagent_status(&s);

        let phase_enum =
            pb::SubagentPhase::try_from(s.phase).unwrap_or(pb::SubagentPhase::Unspecified);
        let phase_str = match phase_enum {
            pb::SubagentPhase::Started => "started",
            pb::SubagentPhase::Fallback => "fallback",
            pb::SubagentPhase::Step => "step",
            pb::SubagentPhase::Synthesizing => "synthesizing",
            pb::SubagentPhase::Completed => "completed",
            pb::SubagentPhase::Failed => "failed",
            pb::SubagentPhase::Unspecified => "step",
        };
        let label = if s.label.is_empty() {
            "worker".to_owned()
        } else {
            s.label.clone()
        };
        let detail = s.detail.clone().unwrap_or_default();

        match phase_enum {
            pb::SubagentPhase::Completed | pb::SubagentPhase::Failed => {
                if self.debug.level >= 1 {
                    let ok = phase_enum == pb::SubagentPhase::Completed;
                    self.log_debug(
                        "subagent",
                        &format!(
                            "finished [{label}] · {} · {}ms",
                            if ok { "ok" } else { "err" },
                            s.elapsed_ms
                        ),
                    );
                }
                self.turn.subagents.retain(|v| v.id != s.subagent_id);
            }
            _ => {
                if self.debug.level >= 1 && phase_enum == pb::SubagentPhase::Started {
                    self.log_debug(
                        "subagent",
                        &format!(
                            "started [{label}] ({}) · {} · {}",
                            s.subagent_id, s.mode, s.resolved_model
                        ),
                    );
                }
                if let Some(existing) = self
                    .turn
                    .subagents
                    .iter_mut()
                    .find(|v| v.id == s.subagent_id)
                {
                    if !s.parent_call_id.is_empty() {
                        existing.parent_call_id = s.parent_call_id;
                    }
                    if !s.mode.is_empty() {
                        existing.mode = s.mode;
                    }
                    existing.label = label;
                    if !s.resolved_model.is_empty() {
                        existing.resolved_model = s.resolved_model;
                    }
                    if s.current_step > 0 {
                        existing.current_step = s.current_step;
                    }
                    if s.max_steps > 0 {
                        existing.max_steps = s.max_steps;
                    }
                    existing.phase = phase_str.to_owned();
                    if matches!(
                        phase_enum,
                        pb::SubagentPhase::Synthesizing | pb::SubagentPhase::Fallback
                    ) || !detail.is_empty()
                    {
                        existing.current_tool.clear();
                        existing.current_tool_call_id.clear();
                    }
                    if !detail.is_empty() {
                        existing.detail = detail;
                    }
                } else {
                    self.turn.subagents.push(SubagentView {
                        id: s.subagent_id,
                        parent_call_id: s.parent_call_id,
                        mode: s.mode,
                        label,
                        resolved_model: s.resolved_model,
                        current_step: s.current_step,
                        max_steps: s.max_steps,
                        tool_count: 0,
                        current_tool: String::new(),
                        current_tool_call_id: String::new(),
                        phase: phase_str.to_owned(),
                        detail,
                        started: Instant::now(),
                    });
                }
            }
        }
    }
}
