use crate::agent::events::ToolCallRequest;
use crate::agent::sandbox::policy::ShellCommandRules;

use super::is_rememberable_shell_tool;
use super::shell_policy::CompiledShellRules;

/// 2-token subcommand tools: `[A] Always` extracts `"{cmd} {subcmd}"` ONLY when a valid
/// non-flag subcommand token is present. Never falls back to 1-token bare tool name.
const TWO_TOKEN_SUBCOMMAND_TOOLS: &[&str] = &[
    "git",
    "cargo",
    "make",
    "npm",
    "pnpm",
    "yarn",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "aws",
    "gcloud",
    "az",
    "nix",
    "flutter",
    "go",
    "rustup",
    "pip",
    "uv",
    "systemctl",
    "gh",
    "vxc",
];

/// Single-token commands that can execute arbitrary code, escalate privileges, mutate
/// permissions/files destructively, or perform arbitrary network transfers.
/// Never auto-extracted by `[A] Always`.
const DANGEROUS_SINGLE_TOKEN_COMMANDS: &[&str] = &[
    // Shells, command wrappers, privilege escalators, arbitrary-exec utilities
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "csh",
    "tcsh",
    "pwsh",
    "powershell",
    "cmd",
    "env",
    "xargs",
    "find",
    "sudo",
    "su",
    "doas",
    "eval",
    "exec",
    "nohup",
    "timeout",
    "watch",
    "nice",
    "ionice",
    "stdbuf",
    "script",
    "strace",
    "ltrace",
    "time",
    "command",
    "builtin",
    // Package/script runners & arbitrary-exec wrappers
    "npx",
    "pnpx",
    "bunx",
    "uvx",
    "pipx",
    "tsx",
    "ts-node",
    // Interpreters, databases & eval-capable text processors
    "python",
    "python3",
    "node",
    "deno",
    "bun",
    "perl",
    "ruby",
    "php",
    "lua",
    "awk",
    "gawk",
    "mawk",
    "nawk",
    "sed",
    "sqlite3",
    "psql",
    "mysql",
    // Destructive, permission-changing, or network/remote tools
    "rm",
    "rmdir",
    "mv",
    "cp",
    "dd",
    "chmod",
    "chown",
    "chgrp",
    "ln",
    "truncate",
    "shred",
    "tee",
    "curl",
    "wget",
    "ssh",
    "scp",
    "rsync",
    "nc",
    "ncat",
    "socat",
    "ftp",
    "sftp",
    "kill",
    "pkill",
    "killall",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSegment {
    /// Raw trimmed segment as scanned from the input command.
    pub raw: String,
    /// Segment after quote-aware removal of leading `NAME=VALUE` assignments.
    pub effective: String,
    /// `effective` with its command head normalized (unquoted, leading `\` stripped, path basename).
    pub normalized: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShellCommand {
    /// Quote-aware segments separated by safe connectors (`&&`, `||`, `|`, `;`).
    pub segments: Vec<ShellSegment>,
    /// True when the command contains unclosed quotes, trailing escapes, empty segments,
    /// redirections, substitutions (`$(`, `${`, backticks), subshells, newlines, or standalone `&`.
    pub has_unsafe_syntax: bool,
    /// Conservative candidate strings checked against `shell_rules.deny`.
    pub deny_candidates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    Normal,
    Single,
    Double,
}

/// Parse a shell command with a conservative single-pass scanner.
pub fn parse_shell_command(cmd: &str) -> ParsedShellCommand {
    let mut state = QuoteState::Normal;
    let mut has_unsafe_syntax = false;
    let mut raw_segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut expect_segment_after_connector = false;

    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        match state {
            QuoteState::Normal => match ch {
                '\\' => {
                    if i + 1 >= chars.len() {
                        has_unsafe_syntax = true;
                        current.push(ch);
                        i += 1;
                    } else {
                        let next = chars[i + 1];
                        if matches!(next, '\n' | '\r') {
                            has_unsafe_syntax = true;
                        }
                        current.push(ch);
                        current.push(next);
                        i += 2;
                    }
                }
                '\'' => {
                    state = QuoteState::Single;
                    current.push(ch);
                    i += 1;
                }
                '"' => {
                    state = QuoteState::Double;
                    current.push(ch);
                    i += 1;
                }
                '>' | '<' | '`' | '(' | ')' | '{' | '}' | '\n' | '\r' => {
                    has_unsafe_syntax = true;
                    current.push(ch);
                    i += 1;
                }
                '$' => {
                    if matches!(chars.get(i + 1), Some('(' | '{')) {
                        has_unsafe_syntax = true;
                        current.push(ch);
                        current.push(chars[i + 1]);
                        i += 2;
                    } else {
                        current.push(ch);
                        i += 1;
                    }
                }
                ';' => {
                    let trimmed = current.trim();
                    if trimmed.is_empty() {
                        has_unsafe_syntax = true;
                    } else {
                        raw_segments.push(trimmed.to_owned());
                    }
                    current.clear();
                    expect_segment_after_connector = true;
                    i += 1;
                }
                '|' => {
                    let trimmed = current.trim();
                    if trimmed.is_empty() {
                        has_unsafe_syntax = true;
                    } else {
                        raw_segments.push(trimmed.to_owned());
                    }
                    current.clear();
                    expect_segment_after_connector = true;
                    if chars.get(i + 1) == Some(&'|') {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                '&' => {
                    if chars.get(i + 1) == Some(&'&') {
                        let trimmed = current.trim();
                        if trimmed.is_empty() {
                            has_unsafe_syntax = true;
                        } else {
                            raw_segments.push(trimmed.to_owned());
                        }
                        current.clear();
                        expect_segment_after_connector = true;
                        i += 2;
                    } else {
                        // Standalone `&` (background execution, `&>`, etc.) is unsafe for allow.
                        has_unsafe_syntax = true;
                        current.push(ch);
                        i += 1;
                    }
                }
                _ => {
                    current.push(ch);
                    i += 1;
                }
            },
            QuoteState::Single => match ch {
                '\'' => {
                    state = QuoteState::Normal;
                    current.push(ch);
                    i += 1;
                }
                '\n' | '\r' => {
                    has_unsafe_syntax = true;
                    current.push(ch);
                    i += 1;
                }
                _ => {
                    current.push(ch);
                    i += 1;
                }
            },
            QuoteState::Double => match ch {
                '\\' => {
                    if i + 1 >= chars.len() {
                        has_unsafe_syntax = true;
                        current.push(ch);
                        i += 1;
                    } else {
                        let next = chars[i + 1];
                        if matches!(next, '\n' | '\r') {
                            has_unsafe_syntax = true;
                        }
                        current.push(ch);
                        current.push(next);
                        i += 2;
                    }
                }
                '"' => {
                    state = QuoteState::Normal;
                    current.push(ch);
                    i += 1;
                }
                '`' | '\n' | '\r' => {
                    has_unsafe_syntax = true;
                    current.push(ch);
                    i += 1;
                }
                '$' => {
                    if matches!(chars.get(i + 1), Some('(' | '{')) {
                        has_unsafe_syntax = true;
                        current.push(ch);
                        current.push(chars[i + 1]);
                        i += 2;
                    } else {
                        current.push(ch);
                        i += 1;
                    }
                }
                _ => {
                    current.push(ch);
                    i += 1;
                }
            },
        }
    }

    if state != QuoteState::Normal {
        has_unsafe_syntax = true;
    }

    let final_trimmed = current.trim();
    if !final_trimmed.is_empty() {
        raw_segments.push(final_trimmed.to_owned());
    } else if expect_segment_after_connector {
        has_unsafe_syntax = true;
    }

    if raw_segments.is_empty() {
        has_unsafe_syntax = true;
    }

    let segments: Vec<ShellSegment> = raw_segments
        .into_iter()
        .map(|raw| {
            let effective = strip_leading_env_assignments(&raw).to_owned();
            let normalized = normalize_command_head(&effective);
            ShellSegment {
                raw,
                effective,
                normalized,
            }
        })
        .collect();

    let mut deny_candidates = Vec::new();
    let mut push_unique = |s: &str| {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !deny_candidates.iter().any(|existing| existing == trimmed) {
            deny_candidates.push(trimmed.to_owned());
        }
    };

    push_unique(cmd);
    let full_effective = strip_leading_env_assignments(cmd);
    push_unique(full_effective);
    push_unique(&normalize_command_head(full_effective));

    for seg in &segments {
        push_unique(&seg.raw);
        push_unique(&seg.effective);
        push_unique(&seg.normalized);
    }

    // Also inspect conservative delimiter-split pieces so nested invocations like
    // `echo "$(git push)"` or `(git push)` are still caught by deny rules.
    for raw_piece in cmd.split(|ch| {
        matches!(
            ch,
            ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | '`' | '{' | '}'
        )
    }) {
        let trimmed = raw_piece.trim();
        if trimmed.is_empty() {
            continue;
        }
        push_unique(trimmed);
        let eff = strip_leading_env_assignments(trimmed);
        push_unique(eff);
        push_unique(&normalize_command_head(eff));
    }

    ParsedShellCommand {
        segments,
        has_unsafe_syntax,
        deny_candidates,
    }
}

/// Quote-aware removal of leading `NAME=VALUE` environment variable assignments.
/// Handles values with spaces such as `FOO="a b" BAR='c d' git push`.
pub fn strip_leading_env_assignments(mut segment: &str) -> &str {
    loop {
        let trimmed = segment.trim_start();
        if trimmed.is_empty() {
            return trimmed;
        }
        let (word_end, eq_pos) = scan_first_word(trimmed);
        if let Some(eq_idx) = eq_pos {
            let name = &trimmed[..eq_idx];
            if is_valid_env_name(name) {
                segment = &trimmed[word_end..];
                continue;
            }
        }
        return trimmed;
    }
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Returns `(word_end_byte_idx, first_unquoted_eq_before_quotes)`.
fn scan_first_word(input: &str) -> (usize, Option<usize>) {
    let mut state = QuoteState::Normal;
    let mut escaped = false;
    let mut seen_quote = false;
    let mut eq_pos = None;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match state {
            QuoteState::Normal => match ch {
                '\\' => escaped = true,
                '\'' => {
                    state = QuoteState::Single;
                    seen_quote = true;
                }
                '"' => {
                    state = QuoteState::Double;
                    seen_quote = true;
                }
                c if c.is_whitespace() => return (idx, eq_pos),
                '=' if !seen_quote && eq_pos.is_none() => {
                    eq_pos = Some(idx);
                }
                _ => {}
            },
            QuoteState::Single => {
                if ch == '\'' {
                    state = QuoteState::Normal;
                }
            }
            QuoteState::Double => match ch {
                '\\' => escaped = true,
                '"' => state = QuoteState::Normal,
                _ => {}
            },
        }
    }
    (input.len(), eq_pos)
}

/// Normalize a command segment for rule matching:
/// - splits into quote/escape-aware tokens (best-effort even on unclosed quotes for `deny`),
/// - normalizes the first token to its path basename after unquoting,
/// - unquotes all subsequent tokens (so `git 'push'`, `git "push"`, `git \push` -> `git push`),
/// - joins tokens with a single ASCII space (so `git  push`, `git\tpush` -> `git push`).
pub fn normalize_command_head(effective: &str) -> String {
    let trimmed = effective.trim_start();
    if trimmed.is_empty() {
        return String::new();
    }
    let words = tokenize_words_lossy(trimmed);
    let Some((first, rest)) = words.split_first() else {
        return trimmed.to_owned();
    };
    let head = basename_of(first);
    if head.is_empty() {
        return trimmed.to_owned();
    }
    let mut out = String::from(head);
    for token in rest {
        out.push(' ');
        out.push_str(token);
    }
    out
}

fn tokenize_words_lossy(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut state = QuoteState::Normal;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            in_word = true;
            continue;
        }
        match state {
            QuoteState::Normal => match ch {
                '\\' => {
                    escaped = true;
                    in_word = true;
                }
                '\'' => {
                    state = QuoteState::Single;
                    in_word = true;
                }
                '"' => {
                    state = QuoteState::Double;
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_word = true;
                }
            },
            QuoteState::Single => {
                if ch == '\'' {
                    state = QuoteState::Normal;
                } else {
                    current.push(ch);
                }
            }
            QuoteState::Double => match ch {
                '\\' => escaped = true,
                '"' => state = QuoteState::Normal,
                _ => current.push(ch),
            },
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

fn basename_of(token: &str) -> &str {
    token
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(token)
}

fn tokenize_words(input: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut state = QuoteState::Normal;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            in_word = true;
            continue;
        }
        match state {
            QuoteState::Normal => match ch {
                '\\' => {
                    escaped = true;
                    in_word = true;
                }
                '\'' => {
                    state = QuoteState::Single;
                    in_word = true;
                }
                '"' => {
                    state = QuoteState::Double;
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_word = true;
                }
            },
            QuoteState::Single => {
                if ch == '\'' {
                    state = QuoteState::Normal;
                } else {
                    current.push(ch);
                }
            }
            QuoteState::Double => match ch {
                '\\' => escaped = true,
                '"' => state = QuoteState::Normal,
                _ => current.push(ch),
            },
        }
    }

    if escaped || state != QuoteState::Normal {
        return None;
    }
    if in_word {
        words.push(current);
    }
    Some(words)
}

fn is_clean_command_name(token: &str) -> bool {
    !token.is_empty()
        && !token.starts_with('-')
        && !token.starts_with('.')
        && !token.contains('/')
        && !token.contains('\\')
        && !token.contains('=')
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
}

fn is_valid_subcommand(token: &str) -> bool {
    !token.is_empty()
        && !token.starts_with('-')
        && !token.starts_with('.')
        && !token.contains('/')
        && !token.contains('\\')
        && !token.contains('=')
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
}

/// Extract safe `shell_rules.allow` prefixes for `[A] Always` from a single `run_shell` command.
///
/// Returns an empty `Vec` if the command contains unsafe shell syntax, any blacklisted
/// dangerous command, a 2-token tool without a valid non-flag subcommand, or any segment
/// matching `rules.deny`.
pub fn extract_shell_allow_prefixes(cmd: &str, rules: &ShellCommandRules) -> Vec<String> {
    let parsed = parse_shell_command(cmd);
    if parsed.has_unsafe_syntax || parsed.segments.is_empty() {
        return Vec::new();
    }
    let compiled = CompiledShellRules::new(rules.clone());
    if compiled.matches_deny(&parsed, cmd).is_some() {
        return Vec::new();
    }

    let mut extracted = Vec::new();
    for seg in &parsed.segments {
        let Some(tokens) = tokenize_words(&seg.effective) else {
            return Vec::new();
        };
        let Some(raw_cmd) = tokens.first() else {
            return Vec::new();
        };
        if !is_clean_command_name(raw_cmd) {
            return Vec::new();
        }
        let lower = raw_cmd.to_ascii_lowercase();
        if DANGEROUS_SINGLE_TOKEN_COMMANDS.contains(&lower.as_str()) {
            return Vec::new();
        }

        let prefix = if TWO_TOKEN_SUBCOMMAND_TOOLS.contains(&lower.as_str()) {
            // Never fall back to 1-token bare tool name for 2-token subcommand tools.
            let Some(subcmd) = tokens.get(1) else {
                return Vec::new();
            };
            if !is_valid_subcommand(subcmd) {
                return Vec::new();
            }
            format!("{raw_cmd} {subcmd}")
        } else {
            raw_cmd.clone()
        };

        // Defense in depth: never suggest a prefix that matches a deny rule.
        let prefix_parsed = parse_shell_command(&prefix);
        if compiled.matches_deny(&prefix_parsed, &prefix).is_some() {
            return Vec::new();
        }

        if !rules.allow.iter().any(|existing| existing == &prefix)
            && !extracted.iter().any(|existing| existing == &prefix)
        {
            extracted.push(prefix);
        }
    }

    extracted
}

/// Extract deduplicated, rememberable `shell_rules.allow` prefixes across a pending `Ask` batch.
/// Only `run_shell` calls are considered (`start_process` and non-shell tools are excluded).
pub fn extract_rememberable_shell_prefixes(
    calls: &[ToolCallRequest],
    rules: &ShellCommandRules,
) -> Vec<String> {
    let mut out = Vec::new();
    for call in calls {
        if !is_rememberable_shell_tool(&call.tool) {
            continue;
        }
        let Some(cmd) = call.args.get("command").and_then(|v| v.as_str()) else {
            continue;
        };
        for prefix in extract_shell_allow_prefixes(cmd, rules) {
            if !out.iter().any(|existing| existing == &prefix) {
                out.push(prefix);
            }
        }
    }
    out
}

/// Extract deduplicated rememberable prefixes from raw JSON event call objects (used by TUI).
pub fn extract_rememberable_shell_prefixes_from_json(
    calls: &[serde_json::Value],
    rules: &ShellCommandRules,
) -> Vec<String> {
    let mut out = Vec::new();
    for call in calls {
        let Some(tool) = call.get("tool").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_rememberable_shell_tool(tool) {
            continue;
        }
        let Some(cmd) = call
            .get("args")
            .and_then(|a| a.get("command"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        for prefix in extract_shell_allow_prefixes(cmd, rules) {
            if !out.iter().any(|existing| existing == &prefix) {
                out.push(prefix);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_env_handles_quoted_spaces() {
        assert_eq!(
            strip_leading_env_assignments(r#"FOO="a b" BAR='c d' git push origin main"#),
            "git push origin main"
        );
        assert_eq!(
            strip_leading_env_assignments("RUST_LOG=debug cargo test"),
            "cargo test"
        );
    }

    #[test]
    fn normalize_head_handles_paths_quotes_and_backslashes() {
        assert_eq!(normalize_command_head("/usr/bin/git push"), "git push");
        assert_eq!(normalize_command_head(r"\git push"), "git push");
        assert_eq!(normalize_command_head("'git' push"), "git push");
        assert_eq!(normalize_command_head(r#""git" push"#), "git push");
        assert_eq!(
            normalize_command_head("git  push origin main"),
            "git push origin main"
        );
        assert_eq!(
            normalize_command_head("git\tpush origin main"),
            "git push origin main"
        );
        assert_eq!(
            normalize_command_head("git 'push' origin main"),
            "git push origin main"
        );
        assert_eq!(
            normalize_command_head(r#"git "push" origin main"#),
            "git push origin main"
        );
        assert_eq!(
            normalize_command_head(r"git \push origin main"),
            "git push origin main"
        );
    }

    #[test]
    fn parser_flags_unsafe_metatokens_and_unclosed_quotes() {
        assert!(!parse_shell_command("git status && git diff").has_unsafe_syntax);
        assert!(parse_shell_command("git status & git diff").has_unsafe_syntax);
        assert!(parse_shell_command("git status > out.txt").has_unsafe_syntax);
        assert!(parse_shell_command("git status $(whoami)").has_unsafe_syntax);
        assert!(parse_shell_command(r#"git status "${HOME}""#).has_unsafe_syntax);
        assert!(parse_shell_command(r#"git status "unclosed"#).has_unsafe_syntax);
        assert!(!parse_shell_command(r#"rg "a && b" src/"#).has_unsafe_syntax);
        assert_eq!(parse_shell_command(r#"rg "a && b" src/"#).segments.len(), 1);
    }

    #[test]
    fn extract_prefixes_blocks_dangerous_commands_and_two_token_fallbacks() {
        let rules = ShellCommandRules {
            deny: vec!["git push".into()],
            ask: vec![],
            allow: vec!["git status".into()],
            unsandboxed_allow: vec![],
        };
        assert_eq!(
            extract_shell_allow_prefixes("cargo test --lib", &rules),
            vec!["cargo test".to_owned()]
        );
        assert_eq!(
            extract_shell_allow_prefixes("git status && git diff", &rules),
            vec!["git diff".to_owned()]
        );
        // Blacklisted single-token commands
        assert!(extract_shell_allow_prefixes("find . -name '*.rs'", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("python3 -c 'print(1)'", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("sh -c 'ls'", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("rm -rf tmp", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("npx create-app", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("uvx ruff check", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("psql -c 'select 1'", &rules).is_empty());
        // 2-token tools with flag/no-subcmd must NOT fall back to 1-token
        assert!(extract_shell_allow_prefixes("git -C repo status", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("docker --context prod ps", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("make -j4", &rules).is_empty());
        assert!(extract_shell_allow_prefixes("git", &rules).is_empty());
        assert_eq!(
            extract_shell_allow_prefixes("terraform plan", &rules),
            vec!["terraform plan".to_owned()]
        );
        assert!(extract_shell_allow_prefixes("terraform -chdir=env plan", &rules).is_empty());
        // Deny conflict
        assert!(extract_shell_allow_prefixes("git push origin main", &rules).is_empty());
        // Compound with one blacklisted segment rejects entire command
        assert!(
            extract_shell_allow_prefixes("cargo test && find . -name '*.rs'", &rules).is_empty()
        );
    }
}
