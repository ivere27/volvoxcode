//! Shared Event Coalescer for external messaging channels (Telegram, Slack, Discord).
//! Handles markdown-safe chunking, 1.2s throttled status edits, and default-deny actor checks.
use crate::rpc::pb;
use std::time::{Duration, Instant};

pub const DEFAULT_EDIT_THROTTLE: Duration = Duration::from_millis(1200);
pub const TELEGRAM_MAX_CHARS: usize = 4096;
pub const SLACK_MAX_CHARS: usize = 3800;

/// Default-deny actor authorization check for external channel bindings.
pub fn is_actor_allowed(binding: &pb::ChannelBinding, actor_id: &str) -> bool {
    !binding.allowed_actor_ids.is_empty()
        && binding
            .allowed_actor_ids
            .iter()
            .any(|allowed| allowed == actor_id)
}

/// Splits long Markdown text into chunks of at most `max_chars` characters,
/// preserving fenced code blocks (` ``` `) across split boundaries.
pub fn split_markdown_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let limit = max_chars.max(64);
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut open_fence: Option<String> = None;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let fence_overhead = if open_fence.is_some() { 5 } else { 0 };
        if !current.is_empty()
            && current.chars().count() + line.chars().count() + fence_overhead > limit
        {
            if open_fence.is_some() {
                if !current.ends_with('\n') {
                    current.push('\n');
                }
                current.push_str("```");
            }
            chunks.push(current);
            current = String::new();
            if let Some(fence) = &open_fence {
                current.push_str(fence);
                current.push('\n');
            }
        }

        if line.chars().count() > limit {
            let mut buf = String::new();
            for ch in line.chars() {
                if buf.chars().count() >= limit - 16 {
                    if !current.is_empty() {
                        chunks.push(std::mem::take(&mut current));
                    }
                    chunks.push(std::mem::take(&mut buf));
                }
                buf.push(ch);
            }
            current.push_str(&buf);
        } else {
            current.push_str(line);
        }

        if trimmed.starts_with("```") {
            if open_fence.is_some() {
                open_fence = None;
            } else {
                let header = trimmed.trim_end_matches(['\r', '\n']).to_string();
                open_fence = Some(header);
            }
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Coalesces rapid status updates (e.g. ToolStarted/ToolFinished) to respect channel rate limits.
pub struct ThrottledStatus {
    min_interval: Duration,
    last_sent: Option<Instant>,
    last_text: String,
}

impl ThrottledStatus {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sent: None,
            last_text: String::new(),
        }
    }

    /// Returns `Some(text)` if enough time elapsed and text changed since the previous emission.
    pub fn should_emit(&mut self, next_text: &str) -> Option<String> {
        if next_text.is_empty() || next_text == self.last_text {
            return None;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_sent {
            if now.duration_since(prev) < self.min_interval {
                return None;
            }
        }
        self.last_sent = Some(now);
        self.last_text = next_text.to_string();
        Some(self.last_text.clone())
    }
}

/// Formats an Interaction into a concise human-readable prompt + (choice_id, label) buttons.
pub fn format_interaction_prompt(ix: &pb::Interaction) -> (String, Vec<(String, String)>) {
    match ix.prompt.as_ref() {
        Some(pb::interaction::Prompt::ToolApproval(p)) => {
            let mut lines = vec!["Tool approval required:".to_string()];
            for call in &p.calls {
                lines.push(format!("• {}", call.summary));
            }
            let mut buttons = vec![(format!("ix:{}:allow_once", ix.id), "Allow Once".into())];
            if let Some(hint) = &p.always_allow {
                let label = match pb::AlwaysAllowKind::try_from(hint.kind) {
                    Ok(pb::AlwaysAllowKind::ShellPrefix) => format!("Always: {}", hint.label),
                    _ => format!("Session: {}", hint.label),
                };
                buttons.push((format!("ix:{}:allow_session", ix.id), label));
            }
            buttons.push((format!("ix:{}:deny", ix.id), "Deny".into()));
            (lines.join("\n"), buttons)
        }
        Some(pb::interaction::Prompt::UserQuestion(q)) => {
            let mut buttons = Vec::new();
            for opt in &q.options {
                buttons.push((format!("ix:{}:opt:{}", ix.id, opt.id), opt.label.clone()));
            }
            (format!("Question:\n{}", q.question), buttons)
        }
        Some(pb::interaction::Prompt::AuthChallenge(a)) => {
            let reason_label = match pb::AuthChallengeReason::try_from(a.reason) {
                Ok(pb::AuthChallengeReason::LoginRequired) => "login required",
                Ok(pb::AuthChallengeReason::CaptchaRequired) => "captcha required",
                _ => "auth required",
            };
            (
                format!(
                    "Authentication required for account '{}' ({}): {}",
                    a.account_id, a.provider_id, reason_label
                ),
                vec![(format!("ix:{}:retry", ix.id), "Retry".into())],
            )
        }
        None => ("Interaction requested".into(), Vec::new()),
    }
}

/// Parses a callback token `"ix:<id>:<action>"` into a `RespondInteractionRequest`.
pub fn parse_interaction_callback(
    callback_data: &str,
    actor: pb::InputOrigin,
) -> Option<pb::RespondInteractionRequest> {
    let rest = callback_data.strip_prefix("ix:")?;
    let (ix_id, action) = rest.split_once(':')?;
    let decision = if action == "allow_once" {
        pb::respond_interaction_request::Decision::ToolApproval(pb::ToolApprovalDecision {
            action: pb::ApprovalAction::AllowOnce as i32,
            ..Default::default()
        })
    } else if action == "allow_session" {
        pb::respond_interaction_request::Decision::ToolApproval(pb::ToolApprovalDecision {
            action: pb::ApprovalAction::AllowSession as i32,
            ..Default::default()
        })
    } else if action == "deny" {
        pb::respond_interaction_request::Decision::ToolApproval(pb::ToolApprovalDecision {
            action: pb::ApprovalAction::Deny as i32,
            ..Default::default()
        })
    } else if let Some(opt_id) = action.strip_prefix("opt:") {
        pb::respond_interaction_request::Decision::UserQuestion(pb::UserQuestionAnswer {
            selected_option_ids: vec![opt_id.to_string()],
            free_text: None,
        })
    } else if action == "retry" {
        pb::respond_interaction_request::Decision::AuthChallenge(pb::AuthChallengeAck {
            retry: true,
        })
    } else {
        return None;
    };
    Some(pb::RespondInteractionRequest {
        interaction_id: ix_id.to_string(),
        actor: Some(actor),
        decision: Some(decision),
    })
}
