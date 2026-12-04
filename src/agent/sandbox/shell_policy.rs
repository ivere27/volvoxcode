use regex::Regex;

use crate::agent::approval::PermissionDecision;
use crate::agent::sandbox::policy::ShellCommandRules;

use super::shell_parse::{parse_shell_command, ParsedShellCommand};

#[derive(Debug, Clone)]
enum CompiledRule {
    Prefix { raw: String },
    Regex { raw: String, regex: Regex },
}

impl CompiledRule {
    fn compile(pattern: &str) -> Option<Self> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(expr) = trimmed.strip_prefix("regex:") {
            let expr = expr.trim();
            if expr.is_empty() {
                return None;
            }
            // Invalid regexes are ignored safely (never panic, fall back conservatively).
            let regex = Regex::new(expr).ok()?;
            Some(Self::Regex {
                raw: trimmed.to_owned(),
                regex,
            })
        } else {
            Some(Self::Prefix {
                raw: trimmed.to_owned(),
            })
        }
    }
}

/// Pre-compiled representation of [`ShellCommandRules`] so regex patterns are compiled once
/// per policy build/update rather than on every tool call.
#[derive(Debug, Clone, Default)]
pub struct CompiledShellRules {
    raw: ShellCommandRules,
    deny: Vec<CompiledRule>,
    ask: Vec<CompiledRule>,
    allow: Vec<CompiledRule>,
    unsandboxed_allow: Vec<CompiledRule>,
}

impl CompiledShellRules {
    pub fn new(rules: ShellCommandRules) -> Self {
        let deny = rules
            .deny
            .iter()
            .filter_map(|p| CompiledRule::compile(p))
            .collect();
        let ask = rules
            .ask
            .iter()
            .filter_map(|p| CompiledRule::compile(p))
            .collect();
        let allow = rules
            .allow
            .iter()
            .filter_map(|p| CompiledRule::compile(p))
            .collect();
        let unsandboxed_allow = rules
            .unsandboxed_allow
            .iter()
            .filter_map(|p| CompiledRule::compile(p))
            .collect();
        Self {
            raw: rules,
            deny,
            ask,
            allow,
            unsandboxed_allow,
        }
    }

    pub fn raw(&self) -> &ShellCommandRules {
        &self.raw
    }

    /// Returns the first matched deny pattern if the command or any segment/candidate matches.
    pub fn matches_deny(&self, parsed: &ParsedShellCommand, raw_cmd: &str) -> Option<String> {
        matches_any_candidate(&self.deny, parsed, raw_cmd)
    }

    /// Returns the first matched ask pattern if the command or any segment/candidate matches.
    pub fn matches_ask(&self, parsed: &ParsedShellCommand, raw_cmd: &str) -> Option<String> {
        matches_any_candidate(&self.ask, parsed, raw_cmd)
    }

    /// Returns `true` only when the command has no unsafe syntax and EVERY non-empty
    /// segment matches at least one allow rule (different segments may match different rules).
    pub fn matches_allow(&self, parsed: &ParsedShellCommand, raw_cmd: &str) -> bool {
        matches_all_segments(&self.allow, parsed, raw_cmd, cfg!(windows))
    }

    /// Returns `true` only when the command has no unsafe syntax and EVERY non-empty
    /// segment matches at least one `unsandboxed_allow` rule (explicitly separate from `allow`).
    pub fn matches_unsandboxed_allow(&self, parsed: &ParsedShellCommand, raw_cmd: &str) -> bool {
        matches_all_segments(&self.unsandboxed_allow, parsed, raw_cmd, cfg!(windows))
    }

    /// Add new allow prefixes at runtime, skipping empty entries, duplicates, and any
    /// entry that conflicts with a deny rule. Returns the actually added prefixes.
    pub fn add_allow_prefixes(&mut self, prefixes: &[String]) -> Vec<String> {
        let mut added = Vec::new();
        for raw in prefixes {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if self.raw.allow.iter().any(|existing| existing == trimmed) {
                continue;
            }
            let parsed = parse_shell_command(trimmed);
            if self.matches_deny(&parsed, trimmed).is_some() {
                continue;
            }
            if let Some(compiled) = CompiledRule::compile(trimmed) {
                self.raw.allow.push(trimmed.to_owned());
                self.allow.push(compiled);
                added.push(trimmed.to_owned());
            }
        }
        added
    }
}

fn matches_any_candidate(
    rules: &[CompiledRule],
    parsed: &ParsedShellCommand,
    raw_cmd: &str,
) -> Option<String> {
    for rule in rules {
        match rule {
            CompiledRule::Prefix { raw } => {
                if parsed
                    .deny_candidates
                    .iter()
                    .any(|cand| command_prefix_matches(cand, raw))
                {
                    return Some(raw.clone());
                }
            }
            CompiledRule::Regex { raw, regex } => {
                if regex.is_match(raw_cmd)
                    || parsed
                        .deny_candidates
                        .iter()
                        .any(|cand| regex.is_match(cand))
                {
                    return Some(raw.clone());
                }
            }
        }
    }
    None
}

fn matches_all_segments(
    rules: &[CompiledRule],
    parsed: &ParsedShellCommand,
    raw_cmd: &str,
    exact_prefix_only: bool,
) -> bool {
    if rules.is_empty() || parsed.has_unsafe_syntax || parsed.segments.is_empty() {
        return false;
    }
    let single_segment = parsed.segments.len() == 1;
    parsed.segments.iter().all(|seg| {
        rules.iter().any(|rule| match rule {
            CompiledRule::Prefix { raw } => {
                if exact_prefix_only {
                    // On Windows PowerShell/cmd, disallow loose prefix matching; require exact line match.
                    seg.effective.trim() == raw.trim()
                } else {
                    command_prefix_matches(&seg.effective, raw)
                }
            }
            CompiledRule::Regex { regex, .. } => {
                regex.is_match(&seg.effective) || (single_segment && regex.is_match(raw_cmd))
            }
        })
    })
}

/// Evaluate a shell command (`run_shell` or `start_process`) using the precedence:
/// 1. `bypass_all` (`--yolo` / `ApprovalMode::BypassAll`) -> Allow (ignores everything)
/// 2. `shell_rules.deny` -> Deny
/// 3. `shell_rules.ask` -> Ask (overrides `allow` and `shell_auto_approve`)
/// 4. `shell_rules.allow` -> Allow
/// 5. `shell_auto_approve` -> Allow
/// 6. `Ask`
pub fn evaluate_shell_command(
    cmd: &str,
    compiled: &CompiledShellRules,
    bypass_all: bool,
    shell_auto_approve: bool,
) -> PermissionDecision {
    if bypass_all {
        return PermissionDecision::Allow;
    }
    let parsed = parse_shell_command(cmd);
    if let Some(rule) = compiled.matches_deny(&parsed, cmd) {
        return PermissionDecision::Deny {
            reason: format!("matched shell deny rule: {rule}"),
        };
    }
    if compiled.matches_ask(&parsed, cmd).is_some() {
        return PermissionDecision::Ask;
    }
    if compiled.matches_allow(&parsed, cmd) {
        return PermissionDecision::Allow;
    }
    if shell_auto_approve {
        return PermissionDecision::Allow;
    }
    PermissionDecision::Ask
}

pub(crate) fn command_prefix_matches(cmd: &str, prefix: &str) -> bool {
    let trimmed_start = prefix.trim_start();
    let requires_arg_ws = trimmed_start.ends_with(char::is_whitespace);
    let norm_prefix: String = trimmed_start
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if norm_prefix.is_empty() {
        return false;
    }
    let norm_cmd = cmd.trim_start();
    let Some(rest) = norm_cmd.strip_prefix(&norm_prefix) else {
        return false;
    };
    if requires_arg_ws {
        rest.starts_with(char::is_whitespace)
    } else {
        rest.is_empty() || rest.starts_with(char::is_whitespace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_is_bypass_all_then_deny_then_ask_then_allow() {
        let compiled = CompiledShellRules::new(ShellCommandRules {
            deny: vec![
                "git push".into(),
                r"regex:^git\s+.*(add|commit|push)\b".into(),
                "regex:[invalid".into(),
            ],
            ask: vec!["cargo publish".into()],
            allow: vec!["git status".into(), "git diff".into(), "cargo".into()],
            unsandboxed_allow: vec!["docker compose".into()],
        });

        // 1. BypassAll (--yolo) ignores deny rules too
        assert_eq!(
            evaluate_shell_command("git push origin main", &compiled, true, false),
            PermissionDecision::Allow
        );

        // 2. Deny enforced when bypass_all == false (even if shell_auto_approve == true)
        assert!(matches!(
            evaluate_shell_command("git push origin main", &compiled, false, true),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            evaluate_shell_command("git status && git push", &compiled, false, true),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            evaluate_shell_command(r#"FOO="a b" /usr/bin/git push"#, &compiled, false, true),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            evaluate_shell_command(r#"git -C repo commit -m "x""#, &compiled, false, true),
            PermissionDecision::Deny { .. }
        ));

        // 3. Ask overrides allow and shell_auto_approve
        assert_eq!(
            evaluate_shell_command("cargo publish --dry-run", &compiled, false, true),
            PermissionDecision::Ask
        );

        // 4. Compound command matching two distinct allow rules (`&&` and `||`)
        assert_eq!(
            evaluate_shell_command("git status && git diff", &compiled, false, false),
            PermissionDecision::Allow
        );
        assert_eq!(
            evaluate_shell_command("git status || git diff", &compiled, false, false),
            PermissionDecision::Allow
        );
        // Compound command where one segment is not allowed must Ask for both `&&` and `||`
        assert_eq!(
            evaluate_shell_command("git status && ls -la", &compiled, false, false),
            PermissionDecision::Ask
        );
        assert_eq!(
            evaluate_shell_command("git status || ls -la", &compiled, false, false),
            PermissionDecision::Ask
        );

        // 5. unsandboxed_allow is strictly separate from allow
        let docker_cmd = if cfg!(windows) {
            "docker compose"
        } else {
            "docker compose up"
        };
        let parsed_docker = parse_shell_command(docker_cmd);
        assert!(compiled.matches_unsandboxed_allow(&parsed_docker, docker_cmd));
        assert!(!compiled.matches_allow(&parsed_docker, docker_cmd));
        if cfg!(windows) {
            // Windows exact-line matching rejects loose prefix extensions.
            let parsed_docker_up = parse_shell_command("docker compose up");
            assert!(!compiled.matches_unsandboxed_allow(&parsed_docker_up, "docker compose up"));
        }
        let parsed_git = parse_shell_command("git status");
        assert!(!compiled.matches_unsandboxed_allow(&parsed_git, "git status"));
    }

    #[test]
    fn invalid_allow_regex_falls_back_to_ask() {
        let compiled = CompiledShellRules::new(ShellCommandRules {
            deny: vec![],
            ask: vec![],
            allow: vec!["regex:[invalid".into(), "rg foo".into()],
            unsandboxed_allow: vec![],
        });
        assert_eq!(
            evaluate_shell_command("git status", &compiled, false, false),
            PermissionDecision::Ask
        );
        assert_eq!(
            evaluate_shell_command(r#"rg "foo bar""#, &compiled, false, false),
            PermissionDecision::Ask
        );
        if cfg!(windows) {
            assert_eq!(
                evaluate_shell_command("rg foo src/", &compiled, false, false),
                PermissionDecision::Ask
            );
            assert_eq!(
                evaluate_shell_command("rg foo", &compiled, false, false),
                PermissionDecision::Allow
            );
        } else {
            assert_eq!(
                evaluate_shell_command("rg foo src/", &compiled, false, false),
                PermissionDecision::Allow
            );
        }
    }
}
