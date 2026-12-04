use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::domain::{Block, Message, Role, TokenUsage};
use crate::tool_codec::ToolParseError;

use super::approval::PermissionDecision;
use super::backend::{AgentBackend, AgentStepRequest};
use super::events::{
    AgentConfig, AgentEvent, AgentRunResult, AgentStatus, AgentStepRecord, OutputStream,
    RunControl, ToolCallRequest, ToolOutput,
};
use super::parser::parse_response;
use super::prompts::{LoadedPrompts, PromptContext, DEFAULT_AST_NOTE, DEFAULT_SUBAGENT_NOTE};
use super::tools::{BrowserControlFn, BrowserFetchFn, SpawnAgentFn, ToolContext, ToolRegistry};
use super::transcript::{MessageHistory, Transcript};

/// Consecutive replies with an unparsable tool envelope before the feedback adds a stronger hint.
const MAX_MALFORMED_STREAK: u32 = 3;
/// Identical consecutive tool-call sets before the model gets an explicit "you are looping" hint.
const REPEAT_WARN_THRESHOLD: u32 = 3;

pub(crate) const SHELL_TOOLS: [&str; 4] = [
    "run_shell",
    "start_process",
    "process_output",
    "stop_process",
];

/// ReAct style coding agent: ask the model, run the tools it requests (read-only ones in
/// parallel), feed observations back, repeat until it answers without tool calls.
///
/// The loop is blocking by design (one CDP round-trip per step) but fully controllable from the
/// outside through [`RunControl`]: cancel it, steer it with new user messages, and observe every
/// step as an [`AgentEvent`]. The workspace host runs it on a supervised blocking worker.
pub struct CodingAgent<B: AgentBackend> {
    backend: B,
    registry: ToolRegistry,
    config: AgentConfig,
    browser_fetch: Option<BrowserFetchFn>,
    browser_control: Option<BrowserControlFn>,
    spawn_agent: Option<SpawnAgentFn>,
    cached_prompts: OnceLock<LoadedPrompts>,
}

impl<B: AgentBackend> CodingAgent<B> {
    pub fn new(backend: B, config: AgentConfig) -> Self {
        let mut registry = ToolRegistry::with_builtin_coding_tools();
        if !config.allow_shell {
            for name in SHELL_TOOLS {
                registry.remove(name);
            }
        }
        if config.temp_chat {
            registry.remove("spawn_agent");
        }
        Self::with_registry(backend, registry, config)
    }

    pub fn with_registry(backend: B, registry: ToolRegistry, config: AgentConfig) -> Self {
        Self {
            backend,
            registry,
            config,
            browser_fetch: None,
            browser_control: None,
            spawn_agent: None,
            cached_prompts: OnceLock::new(),
        }
    }

    pub fn with_browser_fetch(mut self, fetcher: BrowserFetchFn) -> Self {
        self.browser_fetch = Some(fetcher);
        self
    }

    pub fn with_browser_control(mut self, controller: BrowserControlFn) -> Self {
        self.browser_control = Some(controller);
        self
    }

    pub fn with_spawn_agent(mut self, runner: SpawnAgentFn) -> Self {
        self.spawn_agent = Some(runner);
        self
    }

    fn load_prompts(&self) -> &LoadedPrompts {
        self.cached_prompts.get_or_init(|| {
            let workspace_for_instructions = self
                .config
                .load_instructions
                .then_some(self.config.workspace_root.as_path());
            let mut loaded = LoadedPrompts::load(
                self.config.prompts_dir.as_deref(),
                workspace_for_instructions,
            );
            for (source, content) in &self.config.extra_instructions {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    loaded
                        .instruction_blocks
                        .push(super::prompts::InstructionBlock {
                            source: source.clone(),
                            path: std::path::PathBuf::new(),
                            content: trimmed.to_owned(),
                        });
                }
            }
            loaded
        })
    }

    fn prompt_notes(&self) -> (&'static str, &'static str, &'static str) {
        let ast_note = if self.registry.contains("code_outline") {
            DEFAULT_AST_NOTE
        } else {
            ""
        };
        let subagent_note = if self.registry.contains("spawn_agent") {
            DEFAULT_SUBAGENT_NOTE
        } else {
            ""
        };
        let shell_note = if self.config.allow_shell {
            " with run_shell (use start_process for long-running processes)"
        } else {
            " (shell access is disabled)"
        };
        (ast_note, shell_note, subagent_note)
    }

    pub fn build_native_system_prompt(&self, prompts: &LoadedPrompts) -> String {
        let (ast_note, shell_note, subagent_note) = self.prompt_notes();
        prompts.render_native_system_prompt(&PromptContext {
            workspace_root: &self.config.workspace_root,
            ast_note,
            shell_note,
            subagent_note,
            max_calls: self.config.max_tool_calls_per_step.max(1),
            tools_block: "",
            user_task: "",
        })
    }

    pub fn set_omit_system_prompt(&mut self, omit: bool) {
        self.config.omit_system_prompt = omit;
    }

    /// Deterministic SHA-256 digest of the rendered non-native system preamble
    /// (workspace, rules, tool protocol, injected instructions, and `[TOOLS]`).
    /// Returns `None` when no tools are registered (e.g. chat-only profile).
    pub fn system_prompt_digest(&self) -> Option<String> {
        if self.registry.is_empty() {
            return None;
        }
        Some(crate::domain::digest(
            self.build_initial_prompt("").as_bytes(),
        ))
    }

    pub fn build_initial_prompt(&self, user_task: &str) -> String {
        if self.registry.is_empty() {
            return user_task.to_string();
        }
        let prompts = self.load_prompts();
        let tools_block = self
            .registry
            .render_compact_tools_block(&prompts.tool_descriptions);
        let (ast_note, shell_note, subagent_note) = self.prompt_notes();
        prompts.render_initial_prompt(&PromptContext {
            workspace_root: &self.config.workspace_root,
            ast_note,
            shell_note,
            subagent_note,
            max_calls: self.config.max_tool_calls_per_step.max(1),
            tools_block: &tools_block,
            user_task,
        })
    }

    fn result(
        &self,
        scope: &RunScope<'_>,
        status: AgentStatus,
        final_response: String,
        steps: Vec<AgentStepRecord>,
        usage: Option<TokenUsage>,
    ) -> AgentRunResult {
        let result = AgentRunResult {
            task: scope.task.to_string(),
            status,
            final_response,
            steps,
            files_changed: scope.ctx.changed_files(),
            temp_chat: self.config.temp_chat,
            elapsed_ms: scope.start.elapsed().as_millis(),
            inspector_pruned: false,
            usage,
        };
        scope.control.events.emit(AgentEvent::Finished {
            result: result.clone(),
        });
        result
    }

    /// Run the agent to completion (or cancellation / step budget). `Err` means the backend kept
    /// failing; cancellation is reported as `Ok` with [`AgentStatus::Cancelled`].
    pub fn run(&mut self, task: &str, control: &RunControl) -> Result<AgentRunResult, String> {
        let start = Instant::now();
        self.backend.set_cancel(control.cancel.clone());
        self.backend.set_events(control.events.clone());
        let ev = &control.events;
        let max_steps = if self.config.max_steps == 0 {
            usize::MAX
        } else {
            self.config.max_steps
        };
        let max_calls = self.config.max_tool_calls_per_step.max(1);

        ev.emit(AgentEvent::Started {
            task: task.to_string(),
            workspace: self.config.workspace_root.display().to_string(),
            max_steps,
            temp_chat: self.config.temp_chat,
        });

        let mut ctx = ToolContext::new(self.config.workspace_root.clone());
        ctx.environment = self.config.environment.clone();
        ctx.shell_timeout = self.config.shell_timeout;
        ctx.allow_shell = self.config.allow_shell;
        ctx.cancel = control.cancel.clone();
        ctx.browser_fetch = self.browser_fetch.clone();
        ctx.browser_control = self.browser_control.clone();
        ctx.spawn_agent = self.spawn_agent.clone();
        ctx.dedup_reads = !self.config.temp_chat;
        ctx.execution_policy = self.config.execution_policy.clone();
        ctx.volvoxcode_home = self.config.volvoxcode_home.clone();
        ctx.session_tmp_dir = self.config.session_tmp_dir.clone();
        ctx.proxy_uds_path = self.config.proxy_uds_path.clone();
        ctx.proxy_tcp_port = self.config.proxy_tcp_port;
        let scope = RunScope {
            task,
            start,
            control,
            ctx: &ctx,
        };

        let supports_structured = self.backend.supports_native_tools();
        let native_tools = !self.registry.is_empty() && supports_structured;
        let use_structured_chat = self.registry.is_empty()
            && supports_structured
            && (!self.config.prior_history.is_empty()
                || !self.config.extra_instructions.is_empty());
        let context_window = self.backend.context_window();
        let loaded_prompts =
            (native_tools || use_structured_chat).then(|| self.load_prompts().clone());
        let tool_defs = if native_tools {
            loaded_prompts
                .as_ref()
                .map(|p| self.registry.tool_definitions(&p.tool_descriptions))
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let initial = if native_tools || use_structured_chat {
            task.to_string()
        } else {
            let base = if self.config.omit_system_prompt {
                task.to_string()
            } else {
                self.build_initial_prompt(task)
            };
            if self.config.prior_history.is_empty() {
                base
            } else {
                let mut prefix = String::from("[PRIOR_CONVERSATION]\n");
                for msg in &self.config.prior_history {
                    let role = match msg.role {
                        Role::User => "User",
                        Role::Assistant => "Assistant",
                        Role::System | Role::Developer => "System",
                        Role::Tool => "Tool",
                    };
                    let text: String = msg
                        .blocks
                        .iter()
                        .filter_map(|b| match b {
                            Block::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.trim().is_empty() {
                        prefix.push_str(&format!("{role}: {text}\n\n"));
                    }
                }
                prefix.push_str("[/PRIOR_CONVERSATION]\n\n");
                prefix.push_str(&base);
                prefix
            }
        };
        let mut transcript = Transcript::new(initial.clone());
        // User-side parts to send with the next model call (persistent chat sends only these).
        let mut outgoing: Vec<String> = vec![initial];
        let mut msg_history = if let Some(prompts) = loaded_prompts.as_ref() {
            let sys = if native_tools {
                Some(Message {
                    role: Role::System,
                    blocks: vec![Block::Text {
                        text: self.build_native_system_prompt(prompts),
                    }],
                })
            } else {
                let injected = prompts.format_injected_instructions();
                (!injected.trim().is_empty()).then(|| Message {
                    role: Role::System,
                    blocks: vec![Block::Text { text: injected }],
                })
            };
            let mut h = if let Some(first_prior) = self.config.prior_history.first() {
                let mut h = MessageHistory::new(sys, first_prior.clone());
                for msg in self.config.prior_history.iter().skip(1) {
                    h.push(msg.clone());
                }
                h.push(Message::user(task));
                h
            } else {
                MessageHistory::new(sys, Message::user(task))
            };
            let _ = h.compact_for_window(context_window, self.config.context_budget_chars);
            h
        } else {
            MessageHistory::default()
        };
        let mut outgoing_msgs: Vec<Message> = if native_tools || use_structured_chat {
            msg_history.messages().to_vec()
        } else {
            Vec::new()
        };
        let mut total_usage: Option<TokenUsage> = None;
        let mut steps: Vec<AgentStepRecord> = Vec::new();
        let mut malformed_streak = 0u32;
        let mut last_signature: Vec<String> = Vec::new();
        let mut repeat_count = 0u32;
        let mut last_response = String::new();

        for step in 1..=max_steps {
            if control.cancel.is_cancelled() {
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    last_response,
                    steps,
                    total_usage,
                ));
            }
            let mut notes: Vec<String> = Vec::new();

            for msg in control.inbox.drain() {
                self.backend.add_artifacts(&msg.artifacts)?;
                let msg = msg.message;
                ev.emit(AgentEvent::Steered {
                    message: msg.clone(),
                });
                notes.push(format!("user message: {msg}"));
                let part = format!("[USER_MESSAGE]\n{msg}");
                transcript.push_user(part.clone(), false);
                outgoing.push(part);
                if native_tools {
                    let user_msg = Message::user(msg);
                    msg_history.push(user_msg.clone());
                    outgoing_msgs.push(user_msg);
                }
            }

            ev.emit(AgentEvent::StepStarted { step });
            // A persistent session already contains prior turns. Send only the new
            // material; the backend can attach large prompts without resetting it.
            let prompt = if !native_tools && self.config.temp_chat && step > 1 {
                transcript.render(self.config.context_budget_chars)
            } else {
                outgoing.join("\n\n")
            };
            if !native_tools
                && self.config.temp_chat
                && prompt.chars().count() > self.config.context_budget_chars
            {
                return Err("context budget exceeded after compaction; shorten the task or tool results (user instructions were preserved)".into());
            }

            let compacted_messages = if native_tools && step > 1 {
                let compacted = msg_history
                    .compact_for_window(context_window, self.config.context_budget_chars);
                if compacted {
                    ev.emit(AgentEvent::BrowserStage {
                        stage: "context_compacted".into(),
                        detail: format!(
                            "compacted history to {} messages (~{} tokens)",
                            msg_history.messages().len(),
                            msg_history.estimated_tokens()
                        ),
                    });
                    Some(msg_history.messages().to_vec())
                } else if self.config.temp_chat {
                    Some(msg_history.messages().to_vec())
                } else {
                    None
                }
            } else {
                None
            };

            let step_request = AgentStepRequest {
                step,
                messages: if native_tools || use_structured_chat {
                    outgoing_msgs.clone()
                } else {
                    Vec::new()
                },
                compacted_messages,
                tools: if native_tools {
                    tool_defs.clone()
                } else {
                    Vec::new()
                },
                is_first_step: step == 1,
                fallback_prompt: prompt,
            };

            // ---- model call (with retries) ----------------------------------------------
            let mut attempt = 0u32;
            let step_response = loop {
                let mut on_chunk = |chunk: &str| {
                    ev.emit(AgentEvent::ModelChunk {
                        step,
                        text: chunk.to_string(),
                    })
                };
                match self.backend.ask_structured(&step_request, &mut on_chunk) {
                    Ok(r) => break r,
                    Err(err) => {
                        if control.cancel.is_cancelled() {
                            return Ok(self.result(
                                &scope,
                                AgentStatus::Cancelled,
                                last_response,
                                steps,
                                total_usage,
                            ));
                        }
                        attempt += 1;
                        if !self.backend.retry_safe() || attempt > self.config.step_retries {
                            return Err(format!(
                                "step {step} failed after {attempt} attempt(s): {err}"
                            ));
                        }
                        ev.emit(AgentEvent::Retrying {
                            step,
                            attempt,
                            error: err,
                        });
                        if control
                            .cancel
                            .sleep_or_cancelled(Duration::from_millis(500 * u64::from(attempt)))
                        {
                            return Ok(self.result(
                                &scope,
                                AgentStatus::Cancelled,
                                last_response,
                                steps,
                                total_usage,
                            ));
                        }
                    }
                }
            };
            outgoing.clear();
            outgoing_msgs.clear();
            if let Some(u) = &step_response.usage {
                merge_usage(&mut total_usage, u);
                if native_tools {
                    msg_history.record_input_tokens(u.input_tokens);
                }
            }
            let step_usage = step_response.usage.clone();
            let step_timing = step_response.timing;
            let step_thought = crate::domain::StepThought::from_blocks_and_tokens(
                step_response.thoughts.clone(),
                step_usage.as_ref().and_then(|u| u.reasoning_tokens),
            );
            let response = step_response.text.clone();
            last_response = response.clone();
            ev.emit(AgentEvent::ModelResponse {
                step,
                text: response.clone(),
            });
            transcript.push_assistant(response.clone());
            if native_tools {
                let mut blocks = Vec::new();
                for thought in &step_response.thoughts {
                    blocks.push(Block::Thought {
                        thought: thought.clone(),
                    });
                }
                if !response.is_empty() || step_response.tool_calls.is_empty() {
                    blocks.push(Block::Text {
                        text: response.clone(),
                    });
                }
                for tc in &step_response.tool_calls {
                    blocks.push(Block::ToolCall { call: tc.clone() });
                }
                msg_history.push(Message {
                    role: Role::Assistant,
                    blocks,
                });
            }
            if control.cancel.is_cancelled() {
                steps.push(record(
                    step,
                    response,
                    step_thought,
                    step_timing,
                    step_usage,
                    vec![],
                    vec![],
                    notes,
                ));
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    last_response,
                    steps,
                    total_usage,
                ));
            }

            // ---- interpret the reply -----------------------------------------------------
            let mut calls: Vec<ToolCallRequest> = if native_tools {
                step_response
                    .tool_calls
                    .into_iter()
                    .map(|tc| ToolCallRequest {
                        call_id: Some(tc.id),
                        tool: tc.name,
                        args: tc.arguments,
                    })
                    .collect()
            } else {
                let parsed = parse_response(&response);
                if parsed.calls.is_empty() && !parsed.malformed.is_empty() {
                    malformed_streak += 1;
                    notes.extend(parsed.malformed.iter().cloned());
                    for m in &parsed.malformed {
                        ev.emit(AgentEvent::Warning {
                            message: format!("step {step}: {m}"),
                        });
                    }
                    // Never abort on malformed envelopes: keep feeding the parse error back so the
                    // model can correct itself. The step budget and cancellation still bound the run.
                    let cause_hint = match parsed.parse_error.as_ref() {
                        Some(ToolParseError::InvalidJson { line, column, .. }) => {
                            if *line == 1 && *column == 1 {
                                "\nEnsure the ```json block starts directly with `{` (valid JSON only, no prose before `{`)."
                            } else {
                                "\nFix the JSON syntax error (escape newlines as \\n and quotes as \\\" inside strings)."
                            }
                        }
                        Some(ToolParseError::InvalidSchema(_)) => {
                            "\nUse a non-empty \"tool_calls\" array where each item has exact \"tool\" and \"args\" object fields."
                        }
                        Some(ToolParseError::TooManyCalls) => {
                            "\nSplit the tool calls into a smaller batch (at most 128 calls per response)."
                        }
                        None => "",
                    };
                    let streak_hint = if malformed_streak > MAX_MALFORMED_STREAK {
                        format!(
                            "\nThis is malformed attempt {malformed_streak} in a row. Escape every newline inside JSON strings as \\n (never emit a raw line break inside a string), escape quotes as \\\", and split large edits into several smaller tool calls."
                        )
                    } else {
                        String::new()
                    };
                    let fb = format!(
                        "[TOOL_ERROR]\n{}{cause_hint}\nRe-send the call as a single valid ```json code block:\n```json\n{{\"tool_calls\": [{{\"tool\": \"<name>\", \"args\": {{...}}}}]}}\n```{streak_hint}",
                        parsed.malformed.join("\n")
                    );
                    transcript.push_user(fb.clone(), false);
                    outgoing.push(fb);
                    // Deliver user messages typed while the model was failing instead of dropping them.
                    for msg in control.inbox.drain() {
                        self.backend.add_artifacts(&msg.artifacts)?;
                        let msg = msg.message;
                        ev.emit(AgentEvent::Steered {
                            message: msg.clone(),
                        });
                        notes.push(format!("user message: {msg}"));
                        let part = format!("[USER_MESSAGE]\n{msg}");
                        transcript.push_user(part.clone(), false);
                        outgoing.push(part);
                    }
                    steps.push(record(
                        step,
                        response,
                        step_thought,
                        step_timing,
                        step_usage,
                        vec![],
                        vec![],
                        notes,
                    ));
                    continue;
                }
                parsed.calls
            };
            if calls.is_empty() {
                // A user message that arrived while the model was thinking keeps the run going.
                let late = control.inbox.drain();
                if !late.is_empty() {
                    for msg in late {
                        self.backend.add_artifacts(&msg.artifacts)?;
                        let msg = msg.message;
                        ev.emit(AgentEvent::Steered {
                            message: msg.clone(),
                        });
                        notes.push(format!("user message: {msg}"));
                        let part = format!("[USER_MESSAGE]\n{msg}");
                        transcript.push_user(part.clone(), false);
                        outgoing.push(part);
                        if native_tools {
                            let user_msg = Message::user(msg);
                            msg_history.push(user_msg.clone());
                            outgoing_msgs.push(user_msg);
                        }
                    }
                    steps.push(record(
                        step,
                        response,
                        step_thought,
                        step_timing,
                        step_usage,
                        vec![],
                        vec![],
                        notes,
                    ));
                    continue;
                }

                steps.push(record(
                    step,
                    response.clone(),
                    step_thought,
                    step_timing,
                    step_usage,
                    vec![],
                    vec![],
                    notes,
                ));
                return Ok(self.result(
                    &scope,
                    AgentStatus::Completed,
                    response,
                    steps,
                    total_usage,
                ));
            }
            malformed_streak = 0;

            // ---- execute tools -----------------------------------------------------------
            let skipped_calls: Vec<ToolCallRequest> = if calls.len() > max_calls {
                calls.split_off(max_calls)
            } else {
                Vec::new()
            };
            let truncated_calls = skipped_calls.len();
            if truncated_calls > 0 {
                notes.push(format!(
                    "{truncated_calls} tool call(s) beyond the per-step limit were not executed"
                ));
            }

            let plan = self.config.approval_policy.evaluate_batch(&calls);
            let mut approval_outcome = super::approval::ApprovalOutcome::uniform(true);
            if plan.needs_user_approval() {
                let prompt_calls = plan.prompt_calls(&calls);
                let approval_id = crate::domain::id("approval");
                let _approval_guard = control.approvals.register_guard(&approval_id);
                ev.emit(AgentEvent::ToolApprovalRequested {
                    id: approval_id.clone(),
                    step,
                    calls: prompt_calls,
                    call_indices: plan.prompt_indices.clone(),
                    source: None,
                });
                match control
                    .approvals
                    .wait_outcome(&approval_id, &control.cancel)
                {
                    Some(outcome) => {
                        let any_approved = outcome.any_approved();
                        approval_outcome = outcome;
                        ev.emit(AgentEvent::ToolApprovalResolved {
                            id: approval_id,
                            step,
                            approved: any_approved,
                        });
                        let rejected_count = plan
                            .prompt_indices
                            .iter()
                            .enumerate()
                            .filter(|(pos, &idx)| {
                                !approval_outcome
                                    .is_call_approved(calls[idx].call_id.as_deref(), *pos)
                            })
                            .count();
                        if rejected_count > 0 {
                            notes.push(format!(
                                "user rejected {rejected_count} requested tool call(s) in step {step}"
                            ));
                        }
                    }
                    None => {
                        steps.push(record(
                            step,
                            response,
                            step_thought,
                            step_timing,
                            step_usage,
                            calls,
                            vec![],
                            notes,
                        ));
                        return Ok(self.result(
                            &scope,
                            AgentStatus::Cancelled,
                            last_response,
                            steps,
                            total_usage,
                        ));
                    }
                }
            }

            let mut prompt_pos_by_idx = std::collections::HashMap::new();
            for (pos, &idx) in plan.prompt_indices.iter().enumerate() {
                prompt_pos_by_idx.insert(idx, pos);
            }
            let call_approved = |i: usize| -> bool {
                let pos = prompt_pos_by_idx.get(&i).copied().unwrap_or(i);
                approval_outcome.is_call_approved(calls[i].call_id.as_deref(), pos)
            };

            let exec_indices: Vec<usize> = plan
                .decisions
                .iter()
                .enumerate()
                .filter_map(|(i, decision)| match decision {
                    PermissionDecision::Allow => Some(i),
                    PermissionDecision::Ask if call_approved(i) => Some(i),
                    PermissionDecision::Ask | PermissionDecision::Deny { .. } => None,
                })
                .collect();

            let emit_started = |index: usize, call: &ToolCallRequest| {
                ev.emit(AgentEvent::ToolStarted {
                    step,
                    index,
                    tool: call.tool.clone(),
                    args: call.args.clone(),
                })
            };
            let emit_output =
                |index: usize, call: &ToolCallRequest, stream: OutputStream, text: &str| {
                    ev.emit(AgentEvent::ToolOutputChunk {
                        step,
                        index,
                        tool: call.tool.clone(),
                        stream,
                        text: text.to_owned(),
                    })
                };
            let emit_finished = |index: usize, call: &ToolCallRequest, out: &ToolOutput| {
                ev.emit(AgentEvent::ToolFinished {
                    step,
                    index,
                    tool: call.tool.clone(),
                    ok: out.ok,
                    output: out.output.clone(),
                    elapsed_ms: out.elapsed_ms,
                })
            };

            let observations = if exec_indices.len() == calls.len() {
                self.registry.execute_batch(
                    &calls,
                    scope.ctx,
                    &emit_started,
                    &emit_output,
                    &emit_finished,
                )
            } else {
                let exec_calls: Vec<ToolCallRequest> =
                    exec_indices.iter().map(|&i| calls[i].clone()).collect();
                let exec_outputs = if exec_calls.is_empty() {
                    Vec::new()
                } else {
                    self.registry.execute_batch(
                        &exec_calls,
                        scope.ctx,
                        &|local_idx, call| emit_started(exec_indices[local_idx], call),
                        &|local_idx, call, stream, text| {
                            emit_output(exec_indices[local_idx], call, stream, text)
                        },
                        &|local_idx, call, out| emit_finished(exec_indices[local_idx], call, out),
                    )
                };
                let mut exec_iter = exec_outputs.into_iter();
                calls
                    .iter()
                    .enumerate()
                    .zip(plan.decisions.iter())
                    .map(|((i, call), decision)| match decision {
                        PermissionDecision::Allow => exec_iter.next().unwrap_or_else(|| {
                            rejected_output(
                                call.call_id.clone(),
                                &call.tool,
                                "Tool execution missing.",
                            )
                        }),
                        PermissionDecision::Ask if call_approved(i) => {
                            exec_iter.next().unwrap_or_else(|| {
                                rejected_output(
                                    call.call_id.clone(),
                                    &call.tool,
                                    "Tool execution missing.",
                                )
                            })
                        }
                        PermissionDecision::Ask => rejected_output(
                            call.call_id.clone(),
                            &call.tool,
                            "Tool execution rejected by user.",
                        ),
                        PermissionDecision::Deny { reason } => {
                            let msg = if reason.trim().is_empty() {
                                "Tool execution denied by policy.".to_owned()
                            } else {
                                format!("Tool execution denied by policy: {}", reason.trim())
                            };
                            rejected_output(call.call_id.clone(), &call.tool, &msg)
                        }
                    })
                    .collect()
            };
            // Help must reach the model before an action can use it. A help call
            // cannot unlock browser actions from the same model response.
            if calls.iter().zip(&observations).any(|(call, out)| {
                call.tool == "browser_control" && call.args["action"] == "help" && out.ok
            }) {
                ctx.acknowledge_browser_help();
            }
            let artifacts = observations
                .iter()
                .filter(|out| out.ok)
                .flat_map(|out| out.artifacts.iter().cloned())
                .collect::<Vec<_>>();
            self.backend.set_step_artifacts(&artifacts)?;

            // ---- loop detection ----------------------------------------------------------
            let signature: Vec<String> = calls
                .iter()
                .map(|c| format!("{}:{}", c.tool, c.args))
                .collect();
            if signature == last_signature {
                repeat_count += 1;
            } else {
                repeat_count = 1;
                last_signature = signature;
            }
            let mut feedback = format_observations(&observations);
            if truncated_calls > 0 {
                feedback.push_str(&format!(
                    "\n\n[NOTE] Only the first {max_calls} tool calls were executed; {truncated_calls} more were skipped. Re-issue them if still needed."
                ));
            }
            if repeat_count >= REPEAT_WARN_THRESHOLD {
                let msg =
                    format!("the same tool call(s) were issued {repeat_count} times in a row");
                ev.emit(AgentEvent::Warning {
                    message: format!("step {step}: {msg}"),
                });
                notes.push(msg);
                feedback.push_str(
                    "\n\n[WARNING] You are repeating the same tool call(s) with the same arguments. Change your approach (re-read the error, inspect other files) or give your final answer.",
                );
            }
            feedback.push_str("\n\nNext tool call or final answer:");
            transcript.push_user(feedback.clone(), true);
            outgoing.push(feedback);

            if native_tools {
                for (idx, (call, obs)) in calls.iter().zip(&observations).enumerate() {
                    let call_id = obs
                        .call_id
                        .clone()
                        .or_else(|| call.call_id.clone())
                        .unwrap_or_else(|| format!("call_{step}_{idx}"));
                    let content = if obs.ok || obs.output.starts_with("error:") {
                        obs.output.clone()
                    } else {
                        format!("error: {}", obs.output)
                    };
                    let tool_msg = Message {
                        role: Role::Tool,
                        blocks: vec![Block::ToolResult { call_id, content }],
                    };
                    msg_history.push(tool_msg.clone());
                    outgoing_msgs.push(tool_msg);
                }
                for (skip_idx, skipped) in skipped_calls.iter().enumerate() {
                    let call_id = skipped
                        .call_id
                        .clone()
                        .unwrap_or_else(|| format!("call_{step}_skipped_{skip_idx}"));
                    let tool_msg = Message {
                        role: Role::Tool,
                        blocks: vec![Block::ToolResult {
                            call_id,
                            content: format!(
                                "error: tool call skipped because per-step limit ({max_calls}) was exceeded; re-issue if still needed"
                            ),
                        }],
                    };
                    msg_history.push(tool_msg.clone());
                    outgoing_msgs.push(tool_msg);
                }
                if repeat_count >= REPEAT_WARN_THRESHOLD {
                    let warn_msg = Message::user(
                        "[WARNING] You are repeating the same tool call(s) with the same arguments. Change your approach (re-read the error, inspect other files) or give your final answer.",
                    );
                    msg_history.push(warn_msg.clone());
                    outgoing_msgs.push(warn_msg);
                }
            }

            let mut final_timing = step_timing;
            final_timing.tools_ms = observations
                .iter()
                .fold(0u64, |acc, o| acc.saturating_add(o.elapsed_ms));
            steps.push(record(
                step,
                response,
                step_thought,
                final_timing,
                step_usage,
                calls,
                observations,
                notes,
            ));
            if control.cancel.is_cancelled() {
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    last_response,
                    steps,
                    total_usage,
                ));
            }
        }

        ev.emit(AgentEvent::Warning {
            message: format!(
                "step budget of {max_steps} exhausted before the model gave a final answer"
            ),
        });
        Ok(self.result(
            &scope,
            AgentStatus::MaxSteps,
            last_response,
            steps,
            total_usage,
        ))
    }
}

/// Immutable per-run state needed to build the final result.
struct RunScope<'a> {
    task: &'a str,
    start: Instant,
    control: &'a RunControl,
    ctx: &'a ToolContext,
}

#[allow(clippy::too_many_arguments)]
fn record(
    step: usize,
    model_response: String,
    thought: Option<crate::domain::StepThought>,
    timing: crate::domain::StepTiming,
    usage: Option<TokenUsage>,
    tool_calls: Vec<ToolCallRequest>,
    observations: Vec<ToolOutput>,
    notes: Vec<String>,
) -> AgentStepRecord {
    AgentStepRecord {
        step,
        model_response,
        thought,
        timing,
        usage,
        tool_calls,
        observations,
        notes,
    }
}

fn format_observations(observations: &[ToolOutput]) -> String {
    let body: Vec<String> = observations
        .iter()
        .map(|o| {
            format!(
                "[tool: {} | status: {}]\n{}",
                o.tool,
                if o.ok { "ok" } else { "error" },
                o.output
            )
        })
        .collect();
    format!("[TOOL_RESULTS]\n{}", body.join("\n\n"))
}

fn merge_usage(acc: &mut Option<TokenUsage>, step: &TokenUsage) {
    let entry = acc.get_or_insert_with(TokenUsage::default);
    entry.input_tokens = entry.input_tokens.saturating_add(step.input_tokens);
    entry.output_tokens = entry.output_tokens.saturating_add(step.output_tokens);
    if let Some(c) = step.cached_tokens {
        entry.cached_tokens = Some(entry.cached_tokens.unwrap_or(0).saturating_add(c));
    }
    if let Some(r) = step.reasoning_tokens {
        entry.reasoning_tokens = Some(entry.reasoning_tokens.unwrap_or(0).saturating_add(r));
    }
}

fn rejected_output(call_id: Option<String>, tool: &str, message: &str) -> ToolOutput {
    ToolOutput {
        call_id,
        tool: tool.to_string(),
        ok: false,
        output: message.to_string(),
        artifacts: Vec::new(),
        elapsed_ms: 0,
    }
}
