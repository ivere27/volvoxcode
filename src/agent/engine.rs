use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::domain::{Block, Message, Role, TokenUsage};
use crate::tools::{
    codec::{parse_response, ToolParseError},
    ToolContext, ToolPack, ToolRegistry,
};

use super::approval::PermissionDecision;
use super::backend::{AgentBackend, AgentStepRequest};
use super::cancel::CancelToken;
use super::events::{
    AgentConfig, AgentEvent, AgentResumeState, AgentRunResult, AgentStatus, AgentStepRecord,
    OutputStream, RunControl, ToolCallRequest, ToolOutput,
};
use super::prompts::{
    InitialPrompt, LoadedPrompts, PromptContext, DEFAULT_AST_NOTE, DEFAULT_SUBAGENT_NOTE,
};
use super::transcript::{MessageHistory, Transcript};
use super::web_tool_hint::detect_web_tool_hint;

/// Consecutive replies with an unparsable tool envelope before the feedback adds a stronger hint.
const MAX_MALFORMED_STREAK: u32 = 3;
/// Identical consecutive tool-call sets before the model gets an explicit "you are looping" hint.
const REPEAT_WARN_THRESHOLD: u32 = 3;

/// ReAct style coding agent: ask the model, run the tools it requests (parallelizable ones in
/// parallel), feed observations back, repeat until it answers without tool calls.
///
/// The loop is blocking by design (one round-trip per step) but fully controllable from the
/// outside through [`RunControl`]: cancel it, steer it with new user messages, and observe every
/// step as an [`AgentEvent`]. The workspace host runs it on a supervised blocking worker.
pub struct CodingAgent<B: AgentBackend> {
    backend: B,
    registry: ToolRegistry,
    config: AgentConfig,
    cached_prompts: OnceLock<LoadedPrompts>,
}

impl<B: AgentBackend> CodingAgent<B> {
    pub fn new(backend: B, config: AgentConfig) -> Self {
        let mut registry = ToolRegistry::coding_defaults();
        if !config.policy.has_pack(crate::core::model::PACK_SHELL) {
            registry.remove_pack(&ToolPack::SHELL);
        }
        if config.temp_chat {
            registry.remove_pack(&ToolPack::DELEGATE);
        }
        Self::with_registry(backend, registry, config)
    }

    pub fn with_registry(backend: B, registry: ToolRegistry, config: AgentConfig) -> Self {
        Self {
            backend,
            registry,
            config,
            cached_prompts: OnceLock::new(),
        }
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
        let shell_enabled = self.config.policy.has_pack(crate::core::model::PACK_SHELL)
            && self.registry.has_pack(&ToolPack::SHELL);
        let shell_note = if shell_enabled && self.registry.contains("spawn_agent") {
            ": delegate full build/test/lint suites to spawn_agent(mode=\"verify\"); use run_shell for quick single tests, git, or short commands (start_process for background jobs)"
        } else if shell_enabled {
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
            is_web_provider: self.config.is_web_provider,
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

    fn build_tool_reminder(&self) -> &'static str {
        if self.config.is_web_provider {
            "Format note: you are not asked to execute anything. [TOOLS] names are expected to be absent from built-in chat tools, and attachments are not the whole workspace. When you need workspace files, command output, or web/URL fetches (web_fetch/browser_fetch), keep planning internal and reply with ONLY a ```json {\"tool_calls\": [{\"tool\": \"<name>\", \"args\": {...}}]} ``` request (names from [TOOLS]) and my runner will paste the results back; otherwise answer directly."
        } else {
            "[TOOL_REMINDER] To call workspace tools, output a single ```json code block: {\"tool_calls\": [{\"tool\": \"<name>\", \"args\": {...}}]}; otherwise reply directly."
        }
    }

    pub fn build_structured_initial_prompt(
        &self,
        user_task: &str,
        prior_conversation: Option<String>,
    ) -> InitialPrompt {
        let prompts = self.load_prompts();
        let tools_block = self
            .registry
            .render_compact_tools_block(&prompts.tool_descriptions);
        let (ast_note, shell_note, subagent_note) = self.prompt_notes();
        prompts.build_initial_prompt(
            &PromptContext {
                workspace_root: &self.config.workspace_root,
                ast_note,
                shell_note,
                subagent_note,
                max_calls: self.config.max_tool_calls_per_step.max(1),
                tools_block: &tools_block,
                user_task,
                is_web_provider: self.config.is_web_provider,
            },
            prior_conversation,
        )
    }

    pub fn build_initial_prompt(&self, user_task: &str) -> String {
        if self.registry.is_empty() {
            return user_task.to_string();
        }
        self.build_structured_initial_prompt(user_task, None)
            .render_inline()
    }

    #[allow(clippy::too_many_arguments)]
    fn result(
        &self,
        scope: &RunScope<'_>,
        status: AgentStatus,
        final_response: String,
        steps: Vec<AgentStepRecord>,
        usage: Option<TokenUsage>,
        stop_detail: Option<String>,
        final_state: Option<AgentResumeState>,
    ) -> AgentRunResult {
        self.result_with_hint(
            scope,
            status,
            final_response,
            steps,
            usage,
            stop_detail,
            None,
            final_state,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn result_with_hint(
        &self,
        scope: &RunScope<'_>,
        status: AgentStatus,
        final_response: String,
        steps: Vec<AgentStepRecord>,
        usage: Option<TokenUsage>,
        stop_detail: Option<String>,
        user_hint: Option<String>,
        final_state: Option<AgentResumeState>,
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
            stop_detail,
            user_hint,
            final_state,
        };
        scope.control.events.emit(AgentEvent::Finished {
            result: result.clone(),
        });
        result
    }

    /// Run the agent to completion (or cancellation / step budget / stuck / idle timeout).
    /// `Err` means the backend kept failing; cancellation is reported as `Ok` with [`AgentStatus::Cancelled`].
    pub fn run(&mut self, task: &str, control: &RunControl) -> Result<AgentRunResult, String> {
        let start = Instant::now();
        self.backend.set_cancel(control.effective_step_cancel());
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
        ctx.cancel = control.cancel.clone();
        ctx.dedup_reads = !self.config.temp_chat;
        ctx.policy = self.config.policy.clone();
        ctx.volvoxcode_home = self.config.volvoxcode_home.clone();
        ctx.session_tmp_dir = self.config.session_tmp_dir.clone();
        ctx.proxy_uds_path = self.config.proxy_uds_path.clone();
        ctx.proxy_tcp_port = self.config.proxy_tcp_port;
        ctx.live_proxy = self.config.live_proxy.clone();
        ctx.write_scope = self.config.write_scope.clone();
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
                || !self.config.extra_instructions.is_empty()
                || self.config.initial_state.is_some());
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

        let saved_state = self.config.initial_state.as_ref();
        let saved_hist = saved_state.and_then(|s| s.msg_history.as_ref());
        let saved_tr = saved_state.and_then(|s| s.transcript.as_ref());

        let mut resumed_structured = false;
        let mut step1_initial_prompt: Option<InitialPrompt> = None;
        let (mut transcript, mut outgoing) = if !native_tools && !use_structured_chat {
            if let Some(saved_hist) = saved_hist {
                // Cross-transport resume: Native (msg_history) -> Non-native (prompt transcript).
                let resume_task = format!("[RESUME_TASK]\n{task}");
                let initial = if !self.config.omit_system_prompt && !self.registry.is_empty() {
                    let base_chars = self
                        .build_structured_initial_prompt(&resume_task, None)
                        .render_inline()
                        .chars()
                        .count();
                    let prior_budget = self
                        .config
                        .context_budget_chars
                        .saturating_sub(base_chars)
                        .saturating_sub(256)
                        .max(1024);
                    let prior = saved_hist.render_as_prior_conversation(prior_budget);
                    let doc = self.build_structured_initial_prompt(&resume_task, Some(prior));
                    let rendered = doc.render_inline();
                    step1_initial_prompt = Some(doc);
                    rendered
                } else {
                    let base = if self.registry.is_empty() {
                        resume_task
                    } else {
                        format!("{resume_task}\n\n{}", self.build_tool_reminder())
                    };
                    let prior_budget = self
                        .config
                        .context_budget_chars
                        .saturating_sub(base.chars().count())
                        .saturating_sub(256)
                        .max(1024);
                    let prior = saved_hist.render_as_prior_conversation(prior_budget);
                    if prior.trim().is_empty() {
                        base
                    } else {
                        format!("[PRIOR_CONVERSATION]\n{prior}\n[/PRIOR_CONVERSATION]\n\n{base}")
                    }
                };
                (Transcript::new(initial.clone()), vec![initial])
            } else if let Some(saved_tr) = saved_tr {
                // Same-transport resume: Non-native -> Non-native.
                let mut tr = saved_tr.clone();
                let resume_part = format!("[RESUME_TASK]\n{task}");
                tr.push_user(resume_part, false);
                let rendered = tr.render(self.config.context_budget_chars);
                (tr, vec![rendered])
            } else {
                let prior = format_prior_history_text(&self.config.prior_history);
                let initial = if !self.config.omit_system_prompt && !self.registry.is_empty() {
                    let doc = self.build_structured_initial_prompt(task, prior);
                    let rendered = doc.render_inline();
                    step1_initial_prompt = Some(doc);
                    rendered
                } else {
                    let base = if self.registry.is_empty() {
                        task.to_string()
                    } else {
                        format!("{task}\n\n{}", self.build_tool_reminder())
                    };
                    match prior {
                        Some(prior_text) => {
                            format!(
                                "[PRIOR_CONVERSATION]\n{prior_text}\n[/PRIOR_CONVERSATION]\n\n{base}"
                            )
                        }
                        None => base,
                    }
                };
                (Transcript::new(initial.clone()), vec![initial])
            }
        } else if let Some(saved_tr) = saved_tr {
            let mut tr = saved_tr.clone();
            let resume_part = format!("[RESUME_TASK]\n{task}");
            tr.push_user(resume_part, false);
            let rendered = tr.render(self.config.context_budget_chars);
            (tr, vec![rendered])
        } else {
            let initial = task.to_string();
            (Transcript::new(initial.clone()), vec![initial])
        };
        let mut msg_history = if native_tools || use_structured_chat {
            if let Some(saved_hist) = saved_hist {
                resumed_structured = true;
                let mut h = saved_hist.clone();
                h.push(Message::user(task));
                let _ = h.compact_for_window(context_window, self.config.context_budget_chars);
                h
            } else if let Some(prompts) = loaded_prompts.as_ref() {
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
                let mut h = if let Some(saved_tr) = saved_tr {
                    // Cross-transport resume: Non-native (transcript) -> Native (MessageHistory).
                    // Combine prior context and `[RESUME_TASK]` into a single User message so
                    // strict alternating-role OpenAI-compat endpoints never see consecutive user
                    // turns and `MessageHistory::compact` keeps `[RESUME_TASK]` pinned.
                    resumed_structured = true;
                    let prior_budget = (self.config.context_budget_chars * 3) / 4;
                    let prior_ctx = saved_tr.render_prior_context(prior_budget.max(1024));
                    let resume_user = if prior_ctx.trim().is_empty() {
                        format!("[RESUME_TASK]\n{task}")
                    } else {
                        format!(
                            "[PRIOR_CONVERSATION]\n{prior_ctx}\n[/PRIOR_CONVERSATION]\n\n[RESUME_TASK]\n{task}"
                        )
                    };
                    MessageHistory::new(sys, Message::user(resume_user))
                } else if let Some(first_prior) = self.config.prior_history.first() {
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
            }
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
        let mut error_streak = 0u32;
        let mut last_response = String::new();
        let mut stop_trigger: Option<StopTrigger> = None;

        let snapshot_state = |msg_history: &MessageHistory, transcript: &Transcript| {
            Some(AgentResumeState {
                msg_history: (native_tools || use_structured_chat).then(|| msg_history.clone()),
                transcript: Some(transcript.clone()),
            })
        };

        for step in 1..=max_steps {
            if control.cancel.is_cancelled() {
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    last_response,
                    steps,
                    total_usage,
                    None,
                    None,
                ));
            }
            if control.is_idle_triggered() {
                stop_trigger = Some(StopTrigger::IdleTimeout);
                break;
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
                outgoing.push(part.clone());
                if step == 1 {
                    if let Some(doc) = step1_initial_prompt.as_mut() {
                        doc.steering_messages.push(part);
                    }
                }
                if native_tools || use_structured_chat {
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

            let compacted_messages =
                if (native_tools || use_structured_chat) && step == 1 && resumed_structured {
                    Some(msg_history.messages().to_vec())
                } else if (native_tools || use_structured_chat) && step > 1 {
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
                tool_choice: if native_tools && !tool_defs.is_empty() {
                    crate::domain::ToolChoice::Auto
                } else {
                    crate::domain::ToolChoice::Unspecified
                },
                is_first_step: step == 1,
                fallback_prompt: prompt,
                initial_prompt: if step == 1 {
                    step1_initial_prompt.take()
                } else {
                    None
                },
                idle_timeout_secs: self.config.turn_idle_timeout_secs,
                first_byte_timeout_secs: self.config.turn_idle_timeout_secs,
            };

            // ---- model call (with retries) ----------------------------------------------
            let mut attempt = 0u32;
            let mut step_idle_aborted = false;
            let step_response = loop {
                let mut on_chunk = |chunk: &str| {
                    ev.emit(AgentEvent::ModelChunk {
                        step,
                        text: chunk.to_string(),
                    })
                };
                match self.backend.ask_structured(&step_request, &mut on_chunk) {
                    Ok(r) => break Some(r),
                    Err(err) => {
                        if control.cancel.is_cancelled() {
                            return Ok(self.result(
                                &scope,
                                AgentStatus::Cancelled,
                                last_response,
                                steps,
                                total_usage,
                                None,
                                None,
                            ));
                        }
                        if control.is_idle_triggered() {
                            step_idle_aborted = true;
                            break None;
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
                                None,
                                None,
                            ));
                        }
                        if control.is_idle_triggered() {
                            step_idle_aborted = true;
                            break None;
                        }
                    }
                }
            };
            if step_idle_aborted {
                stop_trigger = Some(StopTrigger::IdleTimeout);
                break;
            }
            let step_response = step_response.expect("non-aborted step must have response");
            outgoing.clear();
            outgoing_msgs.clear();
            if let Some(u) = &step_response.usage {
                merge_usage(&mut total_usage, u);
                if native_tools || use_structured_chat {
                    msg_history.record_input_tokens(u.input_tokens);
                }
            }
            let step_usage = step_response.usage.clone();
            let step_timing = step_response.timing;
            let step_finish_reason = step_response.finish_reason.clone();
            let step_thought = crate::domain::StepThought::from_blocks_and_tokens(
                step_response.thoughts.clone(),
                step_usage.as_ref().and_then(|u| u.reasoning_tokens),
            );
            let response = step_response.text.clone();
            last_response = response.clone();
            if let Some(thought) = &step_thought {
                ev.emit(AgentEvent::StepThought {
                    step,
                    thought: thought.clone(),
                    timing: step_timing,
                });
            }
            ev.emit(AgentEvent::ModelResponse {
                step,
                text: response.clone(),
            });
            transcript.push_assistant(response.clone());
            if native_tools || use_structured_chat {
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
                let rec = record(
                    step,
                    response,
                    step_thought,
                    step_timing,
                    step_usage,
                    vec![],
                    vec![],
                    notes,
                    step_finish_reason,
                );
                ev.emit_with(|| AgentEvent::StepCompleted {
                    record: rec.clone(),
                });
                steps.push(rec);
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    last_response,
                    steps,
                    total_usage,
                    None,
                    None,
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
                    let rec = record(
                        step,
                        response,
                        step_thought,
                        step_timing,
                        step_usage,
                        vec![],
                        vec![],
                        notes,
                        step_finish_reason,
                    );
                    ev.emit_with(|| AgentEvent::StepCompleted {
                        record: rec.clone(),
                    });
                    steps.push(rec);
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
                        if native_tools || use_structured_chat {
                            let user_msg = Message::user(msg);
                            msg_history.push(user_msg.clone());
                            outgoing_msgs.push(user_msg);
                        }
                    }
                    let rec = record(
                        step,
                        response,
                        step_thought,
                        step_timing,
                        step_usage,
                        vec![],
                        vec![],
                        notes,
                        step_finish_reason,
                    );
                    ev.emit_with(|| AgentEvent::StepCompleted {
                        record: rec.clone(),
                    });
                    steps.push(rec);
                    continue;
                }

                // Advisory hint only (never auto-sends an extra turn): if a Web chat model
                // replied without calling local tools while referencing built-in Web tool IDs
                // or an unexecuted local tool ID, attach a non-intrusive hint for the user.
                let any_tool_executed = steps.iter().any(|s| !s.tool_calls.is_empty());
                let user_hint = if self.config.is_web_provider
                    && !native_tools
                    && !self.registry.is_empty()
                {
                    detect_web_tool_hint(&response, &self.registry.tool_names(), any_tool_executed)
                } else {
                    None
                };
                if let Some(hint) = &user_hint {
                    ev.emit(AgentEvent::Warning {
                        message: hint.clone(),
                    });
                    notes.push(hint.clone());
                }

                let rec = record(
                    step,
                    response.clone(),
                    step_thought,
                    step_timing,
                    step_usage,
                    vec![],
                    vec![],
                    notes,
                    step_finish_reason,
                );
                ev.emit_with(|| AgentEvent::StepCompleted {
                    record: rec.clone(),
                });
                steps.push(rec);
                return Ok(self.result_with_hint(
                    &scope,
                    AgentStatus::Completed,
                    response,
                    steps,
                    total_usage,
                    None,
                    user_hint,
                    snapshot_state(&msg_history, &transcript),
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

            let pre_version = self.config.policy.version();
            let plan = self.config.policy.evaluate_batch(&calls);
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
                            .filter(|(pos, _)| !approval_outcome.is_position_approved(*pos))
                            .count();
                        if rejected_count > 0 {
                            notes.push(format!(
                                "user rejected {rejected_count} requested tool call(s) in step {step}"
                            ));
                        }
                    }
                    None => {
                        let rec = record(
                            step,
                            response,
                            step_thought,
                            step_timing,
                            step_usage,
                            calls,
                            vec![],
                            notes,
                            step_finish_reason,
                        );
                        ev.emit_with(|| AgentEvent::StepCompleted {
                            record: rec.clone(),
                        });
                        steps.push(rec);
                        return Ok(self.result(
                            &scope,
                            AgentStatus::Cancelled,
                            last_response,
                            steps,
                            total_usage,
                            None,
                            None,
                        ));
                    }
                }
            }

            // Defense-in-depth: if the live policy changed while waiting for approval
            // (e.g. `/permissions -shell` or `/permissions +deny:...`), re-evaluate so
            // any newly-denied call is NEVER executed even if the user clicked Approve.
            let post_plan = if self.config.policy.version() != pre_version {
                Some(self.config.policy.evaluate_batch(&calls))
            } else {
                None
            };

            let mut prompt_pos_by_idx = std::collections::HashMap::new();
            for (pos, &idx) in plan.prompt_indices.iter().enumerate() {
                prompt_pos_by_idx.insert(idx, pos);
            }
            let call_approved = |i: usize| -> bool {
                prompt_pos_by_idx
                    .get(&i)
                    .copied()
                    .map_or(approval_outcome.default_approved, |pos| {
                        approval_outcome.is_position_approved(pos)
                    })
            };
            let post_deny_reason = |i: usize| -> Option<&str> {
                match post_plan.as_ref().and_then(|p| p.decisions.get(i)) {
                    Some(PermissionDecision::Deny { reason }) => Some(reason.as_str()),
                    _ => None,
                }
            };

            let exec_indices: Vec<usize> = plan
                .decisions
                .iter()
                .enumerate()
                .filter_map(|(i, decision)| {
                    if post_deny_reason(i).is_some() {
                        return None;
                    }
                    match decision {
                        PermissionDecision::Allow => Some(i),
                        PermissionDecision::Ask if call_approved(i) => Some(i),
                        PermissionDecision::Ask | PermissionDecision::Deny { .. } => None,
                    }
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
                self.registry.execute_batch_with_call_ids(
                    &calls,
                    scope.ctx,
                    &|i, _| Some(format!("s{step}_c{i}")),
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
                    self.registry.execute_batch_with_call_ids(
                        &exec_calls,
                        scope.ctx,
                        &|local_idx, _| Some(format!("s{step}_c{}", exec_indices[local_idx])),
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
                    .map(|((i, call), decision)| {
                        if let Some(reason) = post_deny_reason(i) {
                            let msg = if reason.trim().is_empty() {
                                "denied by updated policy".to_owned()
                            } else {
                                format!("denied by updated policy: {}", reason.trim())
                            };
                            return rejected_output(call.call_id.clone(), &call.tool, &msg);
                        }
                        match decision {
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
                        }
                    })
                    .collect()
            };
            // Notify tools that this step batch has completed (e.g. progressive help unlock).
            self.registry.on_step_complete(&calls, &observations, &ctx);
            let artifacts = observations
                .iter()
                .filter(|out| out.ok)
                .flat_map(|out| out.artifacts.iter().cloned())
                .collect::<Vec<_>>();
            self.backend.set_step_artifacts(&artifacts)?;

            // ---- loop / stuck detection --------------------------------------------------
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
            if !observations.is_empty() && observations.iter().all(|o| !o.ok) {
                error_streak += 1;
            } else {
                error_streak = 0;
            }
            let repeat_warn_at = self
                .config
                .stuck_repeat_limit
                .filter(|&l| l > 0)
                .map(|l| l.saturating_sub(1).max(2))
                .unwrap_or(REPEAT_WARN_THRESHOLD);
            let mut feedback = format_observations(&observations);
            if truncated_calls > 0 {
                feedback.push_str(&format!(
                    "\n\n[NOTE] Only the first {max_calls} tool calls were executed; {truncated_calls} more were skipped. Re-issue them if still needed."
                ));
            }
            if repeat_count >= repeat_warn_at {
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
            if self.config.is_web_provider {
                feedback.push_str(super::transcript::WEB_TEXT_TOOL_NEXT_FOOTER);
            } else {
                feedback.push_str(super::transcript::TEXT_TOOL_NEXT_FOOTER);
            }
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
                if repeat_count >= repeat_warn_at {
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
            let rec = record(
                step,
                response,
                step_thought,
                final_timing,
                step_usage,
                calls,
                observations,
                notes,
                step_finish_reason,
            );
            ev.emit_with(|| AgentEvent::StepCompleted {
                record: rec.clone(),
            });
            steps.push(rec);
            if control.cancel.is_cancelled() {
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    last_response,
                    steps,
                    total_usage,
                    None,
                    None,
                ));
            }
            if let Some(limit) = self.config.stuck_repeat_limit.filter(|&l| l > 0) {
                if repeat_count >= limit {
                    stop_trigger = Some(StopTrigger::Stuck(format!(
                        "repeated identical tool calls {repeat_count} times"
                    )));
                    break;
                }
            }
            if let Some(limit) = self.config.stuck_error_limit.filter(|&l| l > 0) {
                if error_streak >= limit {
                    stop_trigger = Some(StopTrigger::Stuck(format!(
                        "{error_streak} consecutive failing tool steps"
                    )));
                    break;
                }
            }
        }

        let trigger = stop_trigger.unwrap_or(StopTrigger::MaxSteps);
        let (final_status, stop_detail, warning_msg, synthesis_prompt, synth_note) = match &trigger
        {
            StopTrigger::MaxSteps => (
                AgentStatus::MaxSteps,
                None,
                format!("step budget of {max_steps} exhausted before the model gave a final answer"),
                "[SYSTEM] Step budget reached. Do not emit any tool calls. Synthesize everything discovered or changed so far concisely with exact file:line references and note any remaining unchecked items.".to_owned(),
                "grace synthesis turn after step budget exhaustion".to_owned(),
            ),
            StopTrigger::Stuck(reason) => (
                AgentStatus::Stuck,
                Some(reason.clone()),
                format!("loop stopped by stuck detector: {reason}"),
                format!("[SYSTEM] Execution stopped because the loop appears stuck ({reason}). Do not emit any tool calls. Summarize what you discovered so far, what failed or blocked progress, exact file:line references, and concrete next steps."),
                format!("grace synthesis turn after stuck detection ({reason})"),
            ),
            StopTrigger::IdleTimeout => (
                AgentStatus::IdleTimeout,
                Some("model turn timed out due to inactivity".to_owned()),
                "model turn interrupted by idle watchdog".to_owned(),
                "[SYSTEM] The previous model turn timed out due to inactivity. Do not emit any tool calls. Synthesize all findings from completed steps so far concisely with exact file:line references and note what remains unfinished.".to_owned(),
                "grace synthesis turn after idle timeout".to_owned(),
            ),
        };
        ev.emit(AgentEvent::Warning {
            message: warning_msg,
        });

        if self.config.synthesize_on_stop
            && !self.config.grace_timeout.is_zero()
            && !control.cancel.is_cancelled()
        {
            let synth_step = steps.len().saturating_add(1);
            ev.emit(AgentEvent::Synthesizing { step: synth_step });
            let mut synth_transcript = transcript.clone();
            synth_transcript.push_user(synthesis_prompt.clone(), false);
            let mut synth_outgoing = outgoing.clone();
            synth_outgoing.push(synthesis_prompt.clone());
            let mut synth_history = msg_history.clone();
            let mut synth_outgoing_msgs = outgoing_msgs.clone();
            if native_tools || use_structured_chat {
                let synth_msg = Message::user(synthesis_prompt.clone());
                synth_history.push(synth_msg.clone());
                synth_outgoing_msgs.push(synth_msg);
            }
            let fallback_prompt = if !native_tools && self.config.temp_chat {
                synth_transcript.render(self.config.context_budget_chars)
            } else {
                synth_outgoing.join("\n\n")
            };
            let compacted_messages = if native_tools || use_structured_chat {
                let compacted = synth_history
                    .compact_for_window(context_window, self.config.context_budget_chars);
                if compacted || self.config.temp_chat || matches!(trigger, StopTrigger::IdleTimeout)
                {
                    Some(synth_history.messages().to_vec())
                } else {
                    None
                }
            } else {
                None
            };
            let grace_secs = self.config.grace_timeout.as_secs().max(1);
            let synth_request = AgentStepRequest {
                step: synth_step,
                messages: if native_tools || use_structured_chat {
                    synth_outgoing_msgs
                } else {
                    Vec::new()
                },
                compacted_messages,
                // Keep declared tools for native_tools providers (Anthropic requires `tools`
                // whenever history contains `tool_use`/`tool_result` blocks) and disable calls
                // via `ToolChoice::None`.
                tools: if native_tools {
                    tool_defs.clone()
                } else {
                    Vec::new()
                },
                tool_choice: if native_tools && !tool_defs.is_empty() {
                    crate::domain::ToolChoice::None
                } else {
                    crate::domain::ToolChoice::Unspecified
                },
                is_first_step: false,
                fallback_prompt,
                initial_prompt: None,
                idle_timeout_secs: Some(grace_secs),
                first_byte_timeout_secs: Some(grace_secs),
            };

            let grace_cancel = CancelToken::new();
            let parent_cancel = control.cancel.clone();
            let gc = grace_cancel.clone();
            let grace_timeout = self.config.grace_timeout;
            let (async_watcher, sync_watcher) = if let Ok(rt) =
                tokio::runtime::Handle::try_current()
            {
                let handle = rt.spawn(async move {
                    tokio::select! {
                        _ = parent_cancel.cancelled() => {
                            gc.cancel();
                        }
                        _ = tokio::time::sleep(grace_timeout) => {
                            gc.cancel();
                        }
                    }
                });
                (Some(handle), None)
            } else {
                let done_pair =
                    std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
                let done_bg = done_pair.clone();
                let handle = std::thread::spawn(move || {
                    let deadline = Instant::now() + grace_timeout;
                    let (lock, cvar) = &*done_bg;
                    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*done {
                        if parent_cancel.is_cancelled() || Instant::now() >= deadline {
                            gc.cancel();
                            return;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            gc.cancel();
                            return;
                        }
                        let slice = rem.min(Duration::from_millis(10));
                        let (guard, _) = cvar
                            .wait_timeout(done, slice)
                            .unwrap_or_else(|e| e.into_inner());
                        done = guard;
                    }
                });
                (None, Some((done_pair, handle)))
            };
            self.backend.set_cancel(grace_cancel);
            let mut on_chunk = |chunk: &str| {
                ev.emit(AgentEvent::ModelChunk {
                    step: synth_step,
                    text: chunk.to_string(),
                })
            };
            let synth_res = self.backend.ask_structured(&synth_request, &mut on_chunk);
            if let Some(handle) = async_watcher {
                handle.abort();
            }
            if let Some((done_pair, handle)) = sync_watcher {
                let (lock, cvar) = &*done_pair;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                }
                cvar.notify_all();
                let _ = handle.join();
            }

            if control.cancel.is_cancelled() {
                return Ok(self.result(
                    &scope,
                    AgentStatus::Cancelled,
                    strip_raw_tool_call_blocks(&last_response),
                    steps,
                    total_usage,
                    None,
                    None,
                ));
            }

            match synth_res {
                Ok(synth_resp) => {
                    if let Some(u) = &synth_resp.usage {
                        merge_usage(&mut total_usage, u);
                    }
                    let synth_thought = crate::domain::StepThought::from_blocks_and_tokens(
                        synth_resp.thoughts.clone(),
                        synth_resp.usage.as_ref().and_then(|u| u.reasoning_tokens),
                    );
                    let synth_text = strip_raw_tool_call_blocks(&synth_resp.text);
                    if let Some(thought) = &synth_thought {
                        ev.emit(AgentEvent::StepThought {
                            step: synth_step,
                            thought: thought.clone(),
                            timing: synth_resp.timing,
                        });
                    }
                    ev.emit(AgentEvent::ModelResponse {
                        step: synth_step,
                        text: synth_text.clone(),
                    });
                    if !synth_text.is_empty() {
                        last_response = synth_text.clone();
                        synth_transcript.push_assistant(synth_text.clone());
                        transcript = synth_transcript;
                        if native_tools || use_structured_chat {
                            let mut blocks = Vec::new();
                            for thought in &synth_resp.thoughts {
                                blocks.push(Block::Thought {
                                    thought: thought.clone(),
                                });
                            }
                            blocks.push(Block::Text {
                                text: synth_text.clone(),
                            });
                            synth_history.push(Message {
                                role: Role::Assistant,
                                blocks,
                            });
                            msg_history = synth_history;
                        }
                    } else {
                        last_response = strip_raw_tool_call_blocks(&last_response);
                    }
                    let rec = record(
                        synth_step,
                        synth_text,
                        synth_thought,
                        synth_resp.timing,
                        synth_resp.usage,
                        vec![],
                        vec![],
                        vec![synth_note],
                        synth_resp.finish_reason,
                    );
                    ev.emit_with(|| AgentEvent::StepCompleted {
                        record: rec.clone(),
                    });
                    steps.push(rec);
                }
                Err(err) => {
                    last_response = strip_raw_tool_call_blocks(&last_response);
                    ev.emit(AgentEvent::Warning {
                        message: format!("grace synthesis turn failed: {err}"),
                    });
                }
            }
        } else {
            last_response = strip_raw_tool_call_blocks(&last_response);
        }
        Ok(self.result(
            &scope,
            final_status,
            last_response,
            steps,
            total_usage,
            stop_detail,
            snapshot_state(&msg_history, &transcript),
        ))
    }
}

enum StopTrigger {
    MaxSteps,
    Stuck(String),
    IdleTimeout,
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
    finish_reason: Option<String>,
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
        finish_reason,
    }
}

fn format_prior_history_text(prior_history: &[Message]) -> Option<String> {
    if prior_history.is_empty() {
        return None;
    }
    let mut out = String::new();
    for msg in prior_history {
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
            out.push_str(&format!("{role}: {text}\n\n"));
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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

/// Strips fenced or standalone raw `{"tool_calls": ...}` JSON blocks from a synthesis turn
/// so non-native models that ignore the tool-disabled instruction never leak raw JSON.
pub(crate) fn strip_raw_tool_call_blocks(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_raw_tool_calls_json(trimmed) {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("```") {
        out.push_str(&rest[..start]);
        let after_fence = &rest[start + 3..];
        let Some(end_rel) = after_fence.find("```") else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let block = &after_fence[..end_rel];
        let body = block
            .split_once('\n')
            .map(|(_, b)| b.trim())
            .unwrap_or_else(|| block.trim());
        if !is_raw_tool_calls_json(body) {
            out.push_str(&rest[start..start + 3 + end_rel + 3]);
        }
        rest = &after_fence[end_rel + 3..];
    }
    out.push_str(rest);
    let cleaned = out.trim();
    if is_raw_tool_calls_json(cleaned) {
        String::new()
    } else {
        cleaned.to_owned()
    }
}

fn is_raw_tool_calls_json(s: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(s)
        .ok()
        .and_then(|v| v.as_object().map(|m| m.contains_key("tool_calls")))
        .unwrap_or(false)
}

fn rejected_output(call_id: Option<String>, tool: &str, message: &str) -> ToolOutput {
    ToolOutput {
        call_id,
        tool: tool.to_string(),
        ok: false,
        output: message.to_string(),
        artifacts: Vec::new(),
        elapsed_ms: 0,
        subagent_trace: None,
    }
}
