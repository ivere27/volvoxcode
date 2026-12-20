use crate::domain::{Block, Message, Role as DomainRole};

/// Conversation history kept by the agent loop.
///
/// With a persistent Gemini chat only the newest turn has to be sent, but temporary chats start
/// from scratch every step, so the whole transcript is re-rendered. To keep that bounded, old tool
/// observations are elided first (oldest first) and, as a last resort, whole old turns dropped.
#[derive(Debug, Clone)]
pub struct Transcript {
    turns: Vec<Turn>,
}

#[derive(Debug, Clone)]
struct Turn {
    role: Role,
    text: String,
    /// Observation turns can be replaced by a short stub when the budget is exceeded.
    elidable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
}

/// Footer appended to non-native observation turns instructing the model to emit a text JSON block.
/// Stripped by [`Transcript::render_prior_context`] when resuming a non-native run on a native-tool backend.
pub(crate) const TEXT_TOOL_NEXT_FOOTER: &str = "\n\nNext: output a ```json code block with {\"tool_calls\": [{\"tool\": \"<name>\", \"args\": {...}}]} or give your final answer:";

/// Web-provider variant of [`TEXT_TOOL_NEXT_FOOTER`] framed as a JSON request for the user's
/// local CLI runner, covering local code/shell and web fetch tools while discouraging premature
/// mid-task summaries.
pub(crate) const WEB_TEXT_TOOL_NEXT_FOOTER: &str = "\n\nNext: if the task still needs more reading/searching (for analysis: every relevant file read in full, including truncated ranges, callers/callees, and tests), web/URL fetches (web_fetch/browser_fetch), edits, or build/test steps, reply with ONLY the next ```json {\"tool_calls\": [...]} ``` block using names from [TOOLS] (regardless of built-in chat tools), batching all remaining edits before a single final build/test run (plain text stops the automated loop); give a final summary ONLY when everything is finished and verified:";

/// Number of newest turns that are never touched by compaction.
const KEEP_RECENT: usize = 2;

impl Transcript {
    pub fn new(initial_prompt: String) -> Self {
        Self {
            turns: vec![Turn {
                role: Role::User,
                text: initial_prompt,
                elidable: false,
            }],
        }
    }

    pub fn push_assistant(&mut self, text: impl Into<String>) {
        self.turns.push(Turn {
            role: Role::Assistant,
            text: text.into(),
            elidable: false,
        });
    }

    pub fn push_user(&mut self, text: impl Into<String>, elidable: bool) {
        self.turns.push(Turn {
            role: Role::User,
            text: text.into(),
            elidable,
        });
    }

    fn total_chars(turns: &[Turn]) -> usize {
        turns.iter().map(|t| t.text.chars().count() + 16).sum()
    }

    /// Render the transcript as one prompt, compacting it to roughly `budget_chars`.
    pub fn render(&self, budget_chars: usize) -> String {
        let mut turns = self.turns.clone();
        let n = turns.len();
        let protected_from = n.saturating_sub(KEEP_RECENT);

        // 1) elide old observations
        for i in 1..protected_from {
            if Self::total_chars(&turns) <= budget_chars {
                break;
            }
            if turns[i].elidable {
                let len = turns[i].text.chars().count();
                turns[i].text = format!("[older tool results elided: {len} chars]");
            }
        }

        // 2) drop whole old turns (keep the initial prompt + recent turns)
        let mut dropped = 0usize;
        while Self::total_chars(&turns) > budget_chars && turns.len() > KEEP_RECENT + 1 {
            let end = turns.len().saturating_sub(KEEP_RECENT);
            let Some(index) =
                (1..end).find(|i| turns[*i].role == Role::Assistant || turns[*i].elidable)
            else {
                break;
            };
            turns.remove(index);
            dropped += 1;
        }

        // Bound even the newest bulky observation. Keep all task/steering instructions.
        for i in 1..turns.len() {
            let over = Self::total_chars(&turns).saturating_sub(budget_chars.saturating_sub(256));
            if over == 0 {
                break;
            }
            if turns[i].elidable && turns[i].text.chars().count() > 256 {
                let keep = turns[i]
                    .text
                    .chars()
                    .count()
                    .saturating_sub(over + 128)
                    .max(128);
                let head: String = turns[i].text.chars().take(keep).collect();
                turns[i].text=format!("{head}\n[tool output excerpt truncated to fit context; read smaller ranges for missing detail]");
            }
        }
        let mut out = String::new();
        for (i, t) in turns.iter().enumerate() {
            if i == 0 {
                out.push_str(&t.text);
                continue;
            }
            if i == 1 && dropped > 0 {
                out.push_str(&format!(
                    "\n\n[{dropped} earlier turn(s) omitted to save context]"
                ));
            }
            let label = match t.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
            };
            out.push_str(&format!("\n\n{label}:\n{}", t.text));
        }
        out
    }

    /// Render a non-native transcript as prior context for a native-tool resume, stripping any
    /// text-mode system preamble / `[TOOLS]` block before `[USER_TASK]` and trailing text-mode
    /// JSON tool-call footers so the native model does not receive conflicting tool instructions.
    pub fn render_prior_context(&self, budget_chars: usize) -> String {
        let mut cleaned = self.clone();
        if let Some(first) = cleaned.turns.first_mut() {
            if let Some(task_idx) = first.text.find("[USER_TASK]\n") {
                let mut stripped = String::new();
                if let Some(prior_start) = first.text[..task_idx].find("[PRIOR_CONVERSATION]\n") {
                    if let Some(prior_end_rel) =
                        first.text[prior_start..task_idx].find("[/PRIOR_CONVERSATION]")
                    {
                        let end = prior_start + prior_end_rel + "[/PRIOR_CONVERSATION]".len();
                        stripped.push_str(first.text[prior_start..end].trim());
                        stripped.push_str("\n\n");
                    }
                }
                stripped.push_str(first.text[task_idx..].trim());
                first.text = stripped;
            }
        }
        let footers = [
            TEXT_TOOL_NEXT_FOOTER.trim(),
            WEB_TEXT_TOOL_NEXT_FOOTER.trim(),
        ];
        for turn in &mut cleaned.turns {
            for footer_trimmed in footers {
                if let Some(stripped) = turn.text.trim_end().strip_suffix(footer_trimmed) {
                    turn.text = stripped.trim_end().to_owned();
                    break;
                }
            }
        }
        cleaned.render(budget_chars.max(512))
    }
}

/// Number of newest atomic interaction groups preserved untouched during structured compaction.
const KEEP_RECENT_GROUPS: usize = 2;

/// Structured conversation history and context compactor for native-tool / API agent loops.
///
/// Preserves leading system/developer prompts, the initial user task, and atomic
/// `Assistant(ToolCall...)` <-> following `Tool(ToolResult...)` pairs so compaction never breaks
/// OpenAI/DeepSeek tool-call message schemas.
#[derive(Debug, Clone, Default)]
pub struct MessageHistory {
    messages: Vec<Message>,
    last_measured_input_tokens: Option<u64>,
    chars_at_last_measurement: usize,
    compactions: usize,
}

impl MessageHistory {
    pub fn new(system: Option<Message>, initial_user: Message) -> Self {
        let mut messages = Vec::with_capacity(2);
        if let Some(sys) = system {
            messages.push(sys);
        }
        messages.push(initial_user);
        Self {
            messages,
            last_measured_input_tokens: None,
            chars_at_last_measurement: 0,
            compactions: 0,
        }
    }

    pub fn push(&mut self, msg: Message) {
        self.messages.push(msg);
    }

    pub fn extend<I: IntoIterator<Item = Message>>(&mut self, iter: I) {
        self.messages.extend(iter);
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn compactions(&self) -> usize {
        self.compactions
    }

    pub fn record_input_tokens(&mut self, input_tokens: u64) {
        self.last_measured_input_tokens = Some(input_tokens);
        self.chars_at_last_measurement = Self::total_chars(&self.messages);
    }

    pub fn estimated_chars(&self) -> usize {
        Self::total_chars(&self.messages)
    }

    /// Estimate current prompt tokens, anchored to the most recent real upstream `input_tokens`
    /// measurement when available.
    pub fn estimated_tokens(&self) -> u64 {
        let current_chars = Self::total_chars(&self.messages);
        if let Some(measured) = self.last_measured_input_tokens {
            if current_chars >= self.chars_at_last_measurement {
                let delta_chars = current_chars - self.chars_at_last_measurement;
                return measured.saturating_add((delta_chars as u64).div_ceil(3));
            }
            if self.chars_at_last_measurement > 0 {
                return ((measured as u128 * current_chars as u128)
                    / self.chars_at_last_measurement as u128)
                    .max(1) as u64;
            }
        }
        (current_chars as u64).div_ceil(3)
    }

    /// Returns true when the structured history exceeds 80% of `context_window` (if known)
    /// or exceeds `fallback_budget_chars`.
    pub fn needs_compaction(
        &self,
        context_window: Option<u32>,
        fallback_budget_chars: usize,
    ) -> bool {
        if let Some(window) = context_window.filter(|&w| w > 0) {
            let trigger = (u64::from(window) * 4) / 5;
            self.estimated_tokens() >= trigger
        } else {
            Self::total_chars(&self.messages) > fallback_budget_chars
        }
    }

    /// Compact the history down to ~60% of `context_window` (or ~75% of `fallback_budget_chars`)
    /// when `needs_compaction` triggers. Returns `true` if any messages were compacted/dropped.
    pub fn compact_for_window(
        &mut self,
        context_window: Option<u32>,
        fallback_budget_chars: usize,
    ) -> bool {
        if !self.needs_compaction(context_window, fallback_budget_chars) {
            return false;
        }
        let target_chars = if let Some(window) = context_window.filter(|&w| w > 0) {
            let target_tokens = (u64::from(window) * 3) / 5;
            let chars_per_token = match self.last_measured_input_tokens {
                Some(measured) if measured > 0 && self.chars_at_last_measurement > 0 => {
                    (self.chars_at_last_measurement as u64 / measured).clamp(2, 6)
                }
                _ => 3,
            };
            (target_tokens.saturating_mul(chars_per_token) as usize).max(1024)
        } else {
            ((fallback_budget_chars * 3) / 4).max(1024)
        };
        self.compact(target_chars)
    }

    /// Compact `self.messages` to roughly `target_chars`, preserving system prompt, initial user
    /// task, and atomic `Assistant(ToolCall...)` <-> `Tool(ToolResult...)` pairs.
    pub fn compact(&mut self, target_chars: usize) -> bool {
        if Self::total_chars(&self.messages) <= target_chars {
            return false;
        }

        // Pin leading System/Developer messages plus the first User task message.
        let mut prefix_end = 0usize;
        while prefix_end < self.messages.len()
            && matches!(
                self.messages[prefix_end].role,
                DomainRole::System | DomainRole::Developer
            )
        {
            prefix_end += 1;
        }
        if prefix_end < self.messages.len() && self.messages[prefix_end].role == DomainRole::User {
            prefix_end += 1;
        }

        let prefix: Vec<Message> = self.messages[..prefix_end].to_vec();
        let mut groups = Self::partition_groups(&self.messages[prefix_end..]);
        let mut changed = false;
        let mut dropped_groups = 0usize;

        let current_chars = |groups: &[Vec<Message>]| -> usize {
            Self::total_chars(&prefix) + groups.iter().map(|g| Self::total_chars(g)).sum::<usize>()
        };

        let protected_from = groups.len().saturating_sub(KEEP_RECENT_GROUPS);

        // Pass 1: strip reasoning and shrink old ToolResult payloads (keeping call_id intact).
        for idx in 0..protected_from {
            if current_chars(&groups) <= target_chars {
                break;
            }
            for msg in &mut groups[idx] {
                let before_len = msg.blocks.len();
                msg.blocks.retain(|b| !matches!(b, Block::Thought { .. }));
                if msg.blocks.len() != before_len {
                    changed = true;
                }
                for block in &mut msg.blocks {
                    if let Block::ToolResult { content, .. } = block {
                        let char_len = content.chars().count();
                        if char_len > 160 {
                            *content = format!("[older tool result compacted: {char_len} chars]");
                            changed = true;
                        }
                    }
                }
            }
        }

        // Pass 2: drop oldest atomic interaction groups (preferring assistant/tool groups first).
        while current_chars(&groups) > target_chars && groups.len() > KEEP_RECENT_GROUPS {
            let droppable_end = groups.len().saturating_sub(KEEP_RECENT_GROUPS);
            let idx = (0..droppable_end)
                .find(|&i| {
                    groups[i]
                        .first()
                        .is_some_and(|m| m.role != DomainRole::User)
                })
                .unwrap_or(0);
            groups.remove(idx);
            dropped_groups += 1;
            changed = true;
        }

        // Pass 3: truncate oversized ToolResult payloads even in protected recent groups if needed.
        if current_chars(&groups) > target_chars {
            for gi in 0..groups.len() {
                for mi in 0..groups[gi].len() {
                    for bi in 0..groups[gi][mi].blocks.len() {
                        let over =
                            current_chars(&groups).saturating_sub(target_chars.saturating_sub(256));
                        if over == 0 {
                            break;
                        }
                        if let Block::ToolResult { content, .. } = &mut groups[gi][mi].blocks[bi] {
                            let count = content.chars().count();
                            if count > 512 {
                                let keep = count.saturating_sub(over + 128).max(256);
                                let head: String = content.chars().take(keep).collect();
                                *content = format!(
                                    "{head}\n[tool output truncated to fit context window; read smaller ranges for detail]"
                                );
                                changed = true;
                            }
                        }
                    }
                }
            }
        }

        if !changed {
            return false;
        }

        let mut rebuilt = prefix;
        if dropped_groups > 0 {
            rebuilt.push(Message::user(format!(
                "[{dropped_groups} earlier interaction group(s) compacted to stay within context window]"
            )));
        }
        for group in groups {
            rebuilt.extend(group);
        }
        self.messages = rebuilt;
        self.last_measured_input_tokens = None;
        self.chars_at_last_measurement = 0;
        self.compactions += 1;
        true
    }

    fn partition_groups(tail: &[Message]) -> Vec<Vec<Message>> {
        let mut groups = Vec::new();
        let mut i = 0;
        while i < tail.len() {
            let msg = &tail[i];
            let has_tool_calls = msg.role == DomainRole::Assistant
                && msg
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::ToolCall { .. }));
            if has_tool_calls {
                let mut group = vec![msg.clone()];
                i += 1;
                while i < tail.len() && tail[i].role == DomainRole::Tool {
                    group.push(tail[i].clone());
                    i += 1;
                }
                groups.push(group);
            } else {
                groups.push(vec![msg.clone()]);
                i += 1;
            }
        }
        groups
    }

    fn message_chars(msg: &Message) -> usize {
        let mut chars = 16;
        for block in &msg.blocks {
            chars += match block {
                Block::Text { text } => text.chars().count(),
                Block::Thought { thought } => thought.estimated_chars(),
                Block::ToolCall { call } => {
                    call.name.len()
                        + call.id.len()
                        + call.arguments.to_string().chars().count()
                        + 24
                }
                Block::ToolResult { call_id, content } => {
                    call_id.len() + content.chars().count() + 16
                }
                Block::Artifact { artifact_id } => artifact_id.len() + 16,
            };
        }
        chars
    }

    fn total_chars(messages: &[Message]) -> usize {
        messages.iter().map(Self::message_chars).sum()
    }

    /// Render structured conversation history (excluding system/developer prompts) into a
    /// compact plain-text transcript suitable for `[PRIOR_CONVERSATION]` when resuming a
    /// native-tool run on a non-native backend.
    pub fn render_as_prior_conversation(&self, budget_chars: usize) -> String {
        let mut compacted = self.clone();
        let _ = compacted.compact(budget_chars.max(512));
        let mut out = String::new();
        for msg in &compacted.messages {
            match msg.role {
                DomainRole::System | DomainRole::Developer => continue,
                DomainRole::User => {
                    let mut parts = Vec::new();
                    for block in &msg.blocks {
                        match block {
                            Block::Text { text } if !text.trim().is_empty() => {
                                parts.push(text.trim().to_owned());
                            }
                            Block::Artifact { artifact_id } => {
                                parts.push(format!("[artifact: {artifact_id}]"));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        out.push_str("User:\n");
                        out.push_str(&parts.join("\n"));
                        out.push_str("\n\n");
                    }
                }
                DomainRole::Assistant => {
                    let mut parts = Vec::new();
                    for block in &msg.blocks {
                        match block {
                            Block::Text { text } if !text.trim().is_empty() => {
                                parts.push(text.trim().to_owned());
                            }
                            Block::ToolCall { call } => {
                                parts.push(format!(
                                    "[tool_call: {}({})]",
                                    call.name, call.arguments
                                ));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        out.push_str("Assistant:\n");
                        out.push_str(&parts.join("\n"));
                        out.push_str("\n\n");
                    }
                }
                DomainRole::Tool => {
                    let mut parts = Vec::new();
                    for block in &msg.blocks {
                        if let Block::ToolResult { call_id, content } = block {
                            parts.push(format!("[tool_result: {call_id}]\n{}", content.trim()));
                        }
                    }
                    if !parts.is_empty() {
                        out.push_str("Tool:\n");
                        out.push_str(&parts.join("\n\n"));
                        out.push_str("\n\n");
                    }
                }
            }
        }
        out.trim().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_in_full_when_under_budget() {
        let mut t = Transcript::new("TASK".into());
        t.push_assistant("a1");
        t.push_user("obs1", true);
        let r = t.render(10_000);
        assert_eq!(r, "TASK\n\nAssistant:\na1\n\nUser:\nobs1");
    }

    #[test]
    fn elides_old_observations_before_dropping_turns() {
        let mut t = Transcript::new("TASK".into());
        for i in 0..6 {
            t.push_assistant(format!("call {i}"));
            t.push_user(format!("{}{i}", "x".repeat(2_000)), true);
        }
        let r = t.render(5_000);
        assert!(r.starts_with("TASK"));
        assert!(r.contains("older tool results elided"));
        // newest observation stays intact
        assert!(r.contains(&format!("{}5", "x".repeat(2_000))));
        assert!(r.chars().count() < 6_000);
    }

    #[test]
    fn drops_turns_as_last_resort_but_keeps_task_and_tail() {
        let mut t = Transcript::new("TASK".into());
        for i in 0..10 {
            t.push_assistant(format!("{}{i}", "y".repeat(1_000)));
            t.push_user("ok", false);
        }
        let r = t.render(3_000);
        assert!(r.starts_with("TASK"));
        assert!(r.contains("earlier turn(s) omitted"));
        assert!(r.ends_with("ok"));
    }

    #[test]
    fn render_prior_context_strips_preamble_and_text_tool_footer() {
        let mut t = Transcript::new(
            "Tool Protocol: emit json\n[TOOLS]\nread_file\n\n[USER_TASK]\nRead alpha.txt".into(),
        );
        t.push_assistant("```json\n{\"tool_calls\":[]}\n```");
        t.push_user(
            format!("[TOOL_RESULT read_file ok]\nALPHA_42{TEXT_TOOL_NEXT_FOOTER}"),
            true,
        );
        let rendered = t.render_prior_context(10_000);
        assert!(rendered.contains("[USER_TASK]\nRead alpha.txt"));
        assert!(rendered.contains("ALPHA_42"));
        assert!(!rendered.contains("Tool Protocol:"));
        assert!(!rendered.contains("[TOOLS]"));
        assert!(!rendered.contains("Next: output a ```json code block"));
    }
}
