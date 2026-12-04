use super::{EffectSink, PendingToolApproval, State, SubagentView};
use crate::agent::OutputStream;
use crate::tui::{markdown::Face, transcript::clip, worker::Command};
use serde_json::Value;
use std::time::Instant;

fn job_session_is_temporary(job: &Value) -> Option<bool> {
    match job["request"]["session_mode"]
        .as_str()
        .or_else(|| job["session_mode"].as_str())?
    {
        "temporary" => Some(true),
        "chat" => Some(false),
        _ => None,
    }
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
        let Some(agent_id) = self.active.clone() else {
            self.tool_approvals.clear();
            return false;
        };
        let Some(approval) = self.tool_approvals.pop_front() else {
            return false;
        };
        let remember_shell_allow = if approved && always_allow_shell {
            let prefixes = approval.shell_allow_prefixes;
            let mut added = Vec::new();
            for prefix in &prefixes {
                if !self
                    .options
                    .policy
                    .approval
                    .shell_rules
                    .allow
                    .iter()
                    .any(|existing| existing == prefix)
                {
                    self.options
                        .policy
                        .approval
                        .shell_rules
                        .allow
                        .push(prefix.clone());
                    added.push(prefix.clone());
                }
            }
            if !added.is_empty() {
                if let Some(data) = &self.preferences {
                    if let Err(e) =
                        data.set_shell_rules(self.options.policy.approval.shell_rules.clone())
                    {
                        self.log_error(&format!("Shell allow rule could not be saved: {e}"));
                    }
                }
                for queued in &mut self.tool_approvals {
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
        self.answered_approvals.insert(approval.id.clone());
        self.tool_blocks
            .on_approval_resolved(&approval.id, approved);
        self.phase = if let Some(next) = self.tool_approvals.front() {
            if next.shell_allow_prefixes.is_empty() {
                "approval (Y/N)".into()
            } else {
                "approval (Y/A/N)".into()
            }
        } else if approved {
            "working".into()
        } else {
            "thinking".into()
        };
        self.send(
            sink,
            Command::ApproveTool {
                id: agent_id,
                approval_id: approval.id,
                approved,
                remember_shell_allow,
            },
        );
        true
    }

    pub(super) fn handle_finished(&mut self, job: Value) {
        if let Some(conv_id) = job["conversation_id"].as_str().filter(|s| !s.is_empty()) {
            self.conversation_id = Some(conv_id.to_owned());
        }
        let pending = self.pending_temporary.take();
        self.conversation_temporary = job_session_is_temporary(&job)
            .or(pending)
            .or(self.conversation_temporary);
        self.active = None;
        self.clear_in_flight_turn();
        self.seal_active_tool_block(true);
        self.phase = job["state"].as_str().unwrap_or("finished").into();
        if let Some(text) = job["result"]["final_response"].as_str() {
            if text != self.last_response {
                self.log_markdown(text);
            }
            if !text.is_empty() {
                self.copy_response = text.into();
            }
        }
        if !job["error"].is_null() {
            self.log_error(&format!("! {}", job["error"]));
        }
        let changed = job["result"]["files_changed"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0);
        let elapsed = format!("{:.1}s", self.started.elapsed().as_secs_f64());
        let files_label = format!("{changed} file(s) changed");
        let phase_face = if self.phase == "completed" {
            Face::HIGHLIGHT_BOLD
        } else {
            Face::DANGER_BOLD
        };
        let files_face = if changed > 0 {
            Face::HIGHLIGHT_BOLD
        } else {
            Face::MUTED
        };
        let phase_copy = self.phase.clone();
        if self.debug.level > 0 {
            let err_str = if job["error"].is_null() {
                String::new()
            } else {
                format!(" · error={}", job["error"])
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
        if job["state"] != "completed" {
            self.log("Send a follow-up to continue from the recorded state.");
        }
    }

    pub(super) fn handle_agent_event(&mut self, event: crate::domain::Event) {
        match event.kind.as_str() {
            "started" => {
                if self.debug.level >= 1 {
                    let ws = event.data["workspace"].as_str().unwrap_or("");
                    let temp = event.data["temp_chat"].as_bool().unwrap_or(false);
                    self.log_debug(
                        "agent",
                        &format!(
                            "initialized · workspace={} · temp_chat={temp}",
                            clip(ws, 60)
                        ),
                    );
                }
            }
            crate::domain::EVENT_BROWSER_TURN => {
                if self.debug.level >= 2 {
                    let run_id = event.data["run_id"].as_str().unwrap_or("");
                    self.log_debug("browser", &format!("turn submitted run_id={run_id}"));
                }
            }
            crate::domain::EVENT_BROWSER_SESSION => {
                if self.debug.level >= 1 {
                    let sid = event.data["session_id"].as_str().unwrap_or("");
                    self.log_debug("session", &format!("active session={sid}"));
                }
            }
            "browser_stage" => self.handle_browser_stage_event(&event.data),
            "model_input" => {
                let chars = event.data["chars"].as_u64().unwrap_or(0) as usize;
                self.in_chars += chars;
                if self.debug.level == 1 {
                    self.log_debug(
                        "prompt",
                        &format!("step input {chars}c (turn total {}c)", self.in_chars),
                    );
                }
            }
            "request_payload" => {
                if self.debug.level >= 2 {
                    let req_json = serde_json::to_string_pretty(&event.data["request"])
                        .unwrap_or_else(|_| event.data["request"].to_string());
                    let prompt = event.data["prompt"].as_str().unwrap_or("");
                    self.log_debug_block("request_meta", "", &req_json);
                    self.log_debug_block(
                        "request_prompt",
                        &format!(
                            "{} chars (turn total {}c)",
                            prompt.chars().count(),
                            self.in_chars
                        ),
                        prompt,
                    );
                }
            }
            "model_info" => {
                self.active_model = event.data["model"].as_str().map(str::to_owned);
                if self.debug.level >= 1 {
                    let model = self.active_model.as_deref().unwrap_or("unknown");
                    self.log_debug("model", &format!("active model={model}"));
                }
            }
            "thought_delta" => {
                let step = event.data["step"].as_u64().unwrap_or(1) as usize;
                let block_index = event.data["block_index"].as_u64().unwrap_or(0) as usize;
                let text = event.data["text"].as_str().unwrap_or("");
                if !text.is_empty() {
                    self.phase = "thinking".into();
                    self.tool_blocks.on_thought_delta(
                        step,
                        block_index,
                        text,
                        self.layout.inspector.follow,
                    );
                }
            }
            "thought_redacted" => {
                let step = event.data["step"].as_u64().unwrap_or(1) as usize;
                let block_index = event.data["block_index"].as_u64().unwrap_or(0) as usize;
                let bytes = event.data["bytes"].as_u64().unwrap_or(0) as usize;
                self.phase = "thinking".into();
                self.tool_blocks.on_thought_redacted(
                    step,
                    block_index,
                    bytes,
                    self.layout.inspector.follow,
                );
            }
            "model_chunk" => {
                let text = event.data["text"].as_str().unwrap_or("");
                let was_empty = self.stream.is_empty();
                if !text.is_empty() {
                    self.thinking_preview.clear();
                    self.tool_blocks.finish_active_thought(None);
                }
                self.out_chars += text.chars().count();
                if self.stream.len() + text.len() <= 512 * 1024 {
                    self.stream.push_str(text);
                }
                if self.debug.level >= 1 && !text.is_empty() {
                    if was_empty {
                        self.log_debug("stream", "receiving response stream");
                    }
                    self.phase = format!("stream {}c", self.out_chars);
                }
            }
            "step_usage" | "turn_usage" => {
                if let Some(inp) = event.data["input_tokens"].as_u64() {
                    self.in_tokens = self.in_tokens.saturating_add(inp);
                }
                if let Some(out) = event.data["output_tokens"].as_u64() {
                    self.out_tokens = self.out_tokens.saturating_add(out);
                }
                if let Some(rt) = event.data["reasoning_tokens"].as_u64().filter(|&v| v > 0) {
                    self.tool_blocks.finish_active_thought(Some(rt));
                }
            }
            "model_response" => self.handle_model_response_event(&event.data),
            "tool_approval_requested" => self.handle_tool_approval_requested(&event.data),
            "tool_approval_resolved" => self.handle_tool_approval_resolved(&event.data),
            "tool_started" => self.handle_tool_started(&event.data),
            "tool_output_chunk" => {
                let step = event.data["step"].as_u64().unwrap_or(0) as usize;
                let index = event.data["index"].as_u64().unwrap_or(0) as usize;
                let stream = match event.data["stream"].as_str() {
                    Some("stderr") => OutputStream::Stderr,
                    _ => OutputStream::Stdout,
                };
                let text = event.data["text"].as_str().unwrap_or("");
                self.tool_blocks
                    .on_tool_output_chunk(step, index, stream, text);
            }
            "tool_finished" => self.handle_tool_finished(&event.data),
            "retrying" => {
                if self.debug.level >= 1 {
                    self.phase = format!("retry #{}", event.data["attempt"]);
                    let err = event.data["error"].as_str().unwrap_or("");
                    self.log_debug(
                        "retry",
                        &format!(
                            "step {} attempt #{}: {}",
                            event.data["step"],
                            event.data["attempt"],
                            if self.debug.level >= 2 {
                                err.to_owned()
                            } else {
                                clip(err, 160)
                            }
                        ),
                    );
                }
            }
            "subagent_started" => self.handle_subagent_started(&event.data),
            "subagent_progress" => self.handle_subagent_progress(&event.data),
            "subagent_finished" => self.handle_subagent_finished(&event.data),
            "step_started" => {
                self.stream.clear();
                self.thinking_preview.clear();
                let step = event.data["step"].as_u64().unwrap_or(0);
                self.phase = format!("thinking {step}");
                if self.debug.level >= 1 {
                    self.log_debug("step", &format!("step {step}: building prompt"));
                }
            }
            "steered" => self.log("  Additional instruction delivered."),
            "remote_user_message" => {
                let channel = event.data["channel"].as_str().unwrap_or("remote");
                let actor = event.data["actor"].as_str().unwrap_or("");
                let text = event.data["text"].as_str().unwrap_or("");
                if !text.is_empty() {
                    let who = if actor.is_empty() {
                        format!("[via {channel}]")
                    } else {
                        format!("[via {channel} · {actor}]")
                    };
                    self.log_spans(
                        &format!("\n{who} {text}"),
                        vec![
                            (format!("\n{who} "), Face::ACCENT_BOLD),
                            (text.to_owned(), Face::TEXT),
                        ],
                    );
                }
            }
            "warning" => {
                let msg = event.data["message"].as_str().unwrap_or("");
                if !msg.is_empty() {
                    self.log_warning(msg);
                }
            }
            other => {
                if self.debug.level >= 2 {
                    self.write_debug_log(&format!("event:{other}"), &event.data.to_string());
                }
            }
        }
    }

    fn handle_browser_stage_event(&mut self, data: &Value) {
        let stage = data["stage"].as_str().unwrap_or("browser");
        let detail = data["detail"].as_str().unwrap_or("");
        match stage {
            "thinking" => {
                let label = detail
                    .split_once(" thinking ")
                    .map_or(detail, |(_, rest)| {
                        &detail[detail.len() - rest.len() - "thinking ".len()..]
                    })
                    .trim();
                self.phase = if label.is_empty() {
                    "thinking".into()
                } else {
                    label.to_owned()
                };
                if self.stream.is_empty() && !detail.is_empty() {
                    self.thinking_preview = detail.to_owned();
                }
                if self.debug.level >= 1 {
                    self.log_debug(stage, detail);
                }
            }
            "generating" => {
                self.thinking_preview.clear();
                self.phase = "answering".into();
                if self.debug.level >= 1 {
                    self.log_debug(stage, detail);
                }
            }
            _ => {
                if self.debug.level >= 1 {
                    self.phase = match stage {
                        "acquiring_tab" => "tab:open",
                        "checking_tab" => "tab:check",
                        "navigating_tab" => "tab:nav",
                        "selecting_model" => "set model",
                        "uploading" => "uploading",
                        "prompt_prepared" => "prompting",
                        "submitting" => "submitting",
                        "waiting_stream" => "waiting",
                        "cache_hit" => "cache hit",
                        "session_fallback" => "new tab",
                        other => other,
                    }
                    .into();
                    self.log_debug(stage, detail);
                }
            }
        }
    }

    fn handle_model_response_event(&mut self, data: &Value) {
        self.stream.clear();
        self.thinking_preview.clear();
        self.tool_blocks.finish_active_thought(None);
        let response = data["text"].as_str().unwrap_or("");
        let parse_res = crate::tool_codec::parse(response);
        if self.debug.level >= 2 {
            let call_count = parse_res
                .as_ref()
                .map(|(calls, _)| calls.len())
                .unwrap_or(0);
            self.log_debug(
                "response",
                &format!(
                    "step {} completed · {}c · {call_count} tool call(s)",
                    data["step"],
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
                self.copy_response = crate::tool_codec::visible_prose(response);
            }
        }
        self.last_response = response.into();
    }

    fn handle_tool_approval_requested(&mut self, data: &Value) {
        let approval_id = data["id"].as_str().unwrap_or("").to_owned();
        let step = data["step"].as_u64().unwrap_or(0) as usize;
        let source = data["source"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let calls = data["calls"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let call_indices: Vec<usize> = data["call_indices"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as usize))
                    .collect()
            })
            .unwrap_or_default();
        if !approval_id.is_empty()
            && !self.answered_approvals.contains(&approval_id)
            && !self
                .tool_approvals
                .iter()
                .any(|item| item.id == approval_id)
        {
            let shell_allow_prefixes =
                crate::agent::sandbox::shell_parse::extract_rememberable_shell_prefixes_from_json(
                    calls,
                    &self.options.policy.approval.shell_rules,
                );
            self.tool_approvals.push_back(PendingToolApproval {
                id: approval_id.clone(),
                step,
                source: source.clone(),
                call_count: calls.len(),
                shell_allow_prefixes,
            });
            self.tool_blocks.on_approval_requested(
                approval_id,
                step,
                calls,
                &call_indices,
                source,
                self.layout.inspector.follow,
            );
            self.phase = if self
                .tool_approvals
                .front()
                .is_some_and(|a| !a.shell_allow_prefixes.is_empty())
            {
                "approval (Y/A/N)".into()
            } else {
                "approval (Y/N)".into()
            };
            if self.debug.level >= 1 {
                self.log_debug(
                    "approval",
                    &format!("waiting Y/N for {} tool(s) at step {step}", calls.len()),
                );
            }
        }
    }

    fn handle_tool_approval_resolved(&mut self, data: &Value) {
        let approval_id = data["id"].as_str().unwrap_or("");
        let approved = data["approved"] == true;
        if let Some(idx) = self
            .tool_approvals
            .iter()
            .position(|item| item.id == approval_id)
        {
            self.tool_approvals.remove(idx);
        }
        self.tool_blocks.on_approval_resolved(approval_id, approved);
        if !self.answered_approvals.remove(approval_id)
            && self.active.is_some()
            && self.tool_approvals.is_empty()
        {
            self.phase = if approved { "working" } else { "thinking" }.into();
        }
    }

    fn handle_tool_started(&mut self, data: &Value) {
        let step = data["step"].as_u64().unwrap_or(0) as usize;
        let index = data["index"].as_u64().unwrap_or(0) as usize;
        let tool = data["tool"].as_str().unwrap_or("tool");
        self.phase = if self.debug.level >= 1 {
            format!("tool:{tool}")
        } else {
            "working".into()
        };
        let args = &data["args"];
        self.tool_blocks.on_tool_started(
            step,
            index,
            tool.to_owned(),
            args.clone(),
            self.layout.inspector.follow,
        );
        if self.debug.level >= 2 {
            let pretty_args =
                serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
            self.log_debug_block("tool_args", tool, &pretty_args);
        }
    }

    fn handle_tool_finished(&mut self, data: &Value) {
        let step = data["step"].as_u64().unwrap_or(0) as usize;
        let index = data["index"].as_u64().unwrap_or(0) as usize;
        let ok = data["ok"] != false;
        let elapsed = data["elapsed_ms"].as_u64().unwrap_or(0);
        let tool = data["tool"].as_str().unwrap_or("tool");
        let out = data["output"].as_str().unwrap_or("");
        self.tool_blocks
            .on_tool_finished(step, index, tool, ok, out.to_owned(), elapsed);
        if self.debug.level >= 2 {
            let header = format!("{tool} · {} · {elapsed}ms", if ok { "ok" } else { "err" });
            if out.is_empty() {
                self.log_debug("tool_done", &header);
            } else {
                self.log_debug_block("tool_done", &header, out);
            }
        } else if self.debug.level == 1 {
            self.log_debug(
                "tool_done",
                &format!("{tool} · {} · {elapsed}ms", if ok { "ok" } else { "err" }),
            );
        }
    }

    fn handle_subagent_started(&mut self, data: &Value) {
        let id = data["id"].as_str().unwrap_or("").to_owned();
        let label = data["label"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| data["task"].as_str())
            .unwrap_or("worker")
            .to_owned();
        if self.debug.level >= 1 && !id.is_empty() {
            self.log_debug("subagent", &format!("started [{label}] ({id})"));
        }
        if !id.is_empty() {
            self.tool_blocks.on_subagent_started(&id, &label);
            if let Some(existing) = self.subagents.iter_mut().find(|s| s.id == id) {
                existing.label = label;
                existing.phase = "starting".into();
                existing.detail.clear();
            } else {
                self.subagents.push(SubagentView {
                    id,
                    label,
                    phase: "starting".into(),
                    detail: String::new(),
                    started: Instant::now(),
                });
            }
        }
    }

    fn handle_subagent_progress(&mut self, data: &Value) {
        let id = data["id"].as_str().unwrap_or("");
        let phase = data["phase"].as_str().unwrap_or("working").to_owned();
        let detail = data["detail"].as_str().unwrap_or("").to_owned();
        if self.debug.level >= 2 && !id.is_empty() {
            let label = data["label"].as_str().unwrap_or("worker");
            self.log_debug(
                "subagent",
                &format!("[{label}] {phase} · {}", clip(&detail, 120)),
            );
        }
        if !id.is_empty() {
            self.tool_blocks.on_subagent_progress(id, &phase, &detail);
        }
        if let Some(sub) = self.subagents.iter_mut().find(|s| s.id == id) {
            sub.phase = phase;
            sub.detail = detail;
        } else if !id.is_empty() {
            let label = data["label"].as_str().unwrap_or("worker").to_owned();
            self.subagents.push(SubagentView {
                id: id.to_owned(),
                label,
                phase,
                detail,
                started: Instant::now(),
            });
        }
    }

    fn handle_subagent_finished(&mut self, data: &Value) {
        let id = data["id"].as_str().unwrap_or("");
        let ok = data["ok"] != false;
        let elapsed = data["elapsed_ms"].as_u64().unwrap_or(0);
        if !id.is_empty() {
            self.tool_blocks.on_subagent_finished(id, ok, elapsed);
        }
        if self.debug.level >= 1 && !id.is_empty() {
            let label = data["label"].as_str().unwrap_or("worker");
            self.log_debug(
                "subagent",
                &format!(
                    "finished [{label}] · {} · {elapsed}ms",
                    if ok { "ok" } else { "err" }
                ),
            );
        }
        self.subagents.retain(|s| s.id != id);
    }
}
