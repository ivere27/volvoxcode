//! Tool call codec using a single Markdown ```json {"tool_calls": [...]} code fence.
//!
//! A single fenced block renders as one verbatim `<pre><code>` DOM node in web chats,
//! avoiding Markdown mangling and multi-node split failures. Consolidates the legacy
//! `tool_codec.rs` and `agent/parser.rs` into one cohesive module.

use std::collections::BTreeSet;
use std::fmt;

use serde_json::Value;

use crate::agent::events::ToolCallRequest;

pub const INSTRUCTIONS: &str = "To request CLIENT tools, emit a single ```json code block with a \"tool_calls\" array. Never invent tool results. Stop and wait after requests. Example format:\n```json\n{\"tool_calls\": [{\"tool\": \"exact_name\", \"args\": {}}]}\n```\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolParseError {
    InvalidJson {
        message: String,
        line: usize,
        column: usize,
    },
    InvalidSchema(String),
    TooManyCalls,
}

impl fmt::Display for ToolParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson { message, .. } => write!(f, "invalid tool JSON: {message}"),
            Self::InvalidSchema(msg) => write!(f, "{msg}"),
            Self::TooManyCalls => write!(f, "maximum 128 tool calls per response"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedResponse {
    pub calls: Vec<ToolCallRequest>,
    pub prose: String,
    pub malformed: Vec<String>,
    pub parse_error: Option<ToolParseError>,
}

pub fn parse_response_with_tools(
    response: &str,
    allowed_tools: &BTreeSet<String>,
) -> ParsedResponse {
    match parse_with_tools(response, Some(allowed_tools)) {
        Ok((calls, prose)) => ParsedResponse {
            calls,
            prose,
            malformed: Vec::new(),
            parse_error: None,
        },
        Err(error) => ParsedResponse {
            calls: Vec::new(),
            prose: String::new(),
            malformed: vec![error.to_string()],
            parse_error: Some(error),
        },
    }
}

pub fn parse_response(response: &str) -> ParsedResponse {
    match parse_with_tools(response, None) {
        Ok((calls, prose)) => ParsedResponse {
            calls,
            prose,
            malformed: Vec::new(),
            parse_error: None,
        },
        Err(error) => ParsedResponse {
            calls: Vec::new(),
            prose: String::new(),
            malformed: vec![error.to_string()],
            parse_error: Some(error),
        },
    }
}

pub fn parse_tool_calls(response: &str) -> Vec<ToolCallRequest> {
    parse_response(response).calls
}

pub(crate) fn toggle_fence(trimmed: &str, fence: &mut Option<char>) -> bool {
    if !(trimmed.starts_with("```") || trimmed.starts_with("~~~")) {
        return false;
    }
    let marker = trimmed.chars().next();
    if *fence == marker {
        *fence = None;
    } else if fence.is_none() {
        *fence = marker;
    }
    true
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let marker = if trimmed.starts_with("```") {
        '`'
    } else if trimmed.starts_with("~~~") {
        '~'
    } else {
        return None;
    };
    let len = trimmed.chars().take_while(|&c| c == marker).count();
    let info = trimmed[len..].trim();
    Some((marker, len, info))
}

fn is_fence_close(trimmed: &str, marker: char, min_len: usize) -> bool {
    trimmed.len() >= min_len && trimmed.chars().all(|c| c == marker)
}

fn is_json_fence_info(info: &str) -> bool {
    let lang = info.split_whitespace().next().unwrap_or("");
    lang.is_empty() || lang.eq_ignore_ascii_case("json")
}

fn looks_like_tool_call_json(inner: &str) -> bool {
    let s = inner
        .trim_start()
        .trim_start_matches('\u{feff}')
        .trim_start();
    if !s.starts_with('{') {
        return false;
    }
    let head: String = s.chars().take(96).collect();
    head.contains("\"tool_calls\"")
}

fn is_plausible_tool_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(
            name,
            "exact_name" | "example" | "example_tool" | "tool_name"
        )
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

enum EnvelopeMatch {
    /// Confirmed tool call batch to execute.
    Execute(Vec<ToolCallRequest>),
    /// Ordinary prose JSON example; keep in visible output.
    Prose,
}

fn classify_fenced_json(
    inner: &str,
    allowed_tools: Option<&BTreeSet<String>>,
) -> Result<EnvelopeMatch, ToolParseError> {
    let trimmed = inner.trim().trim_start_matches('\u{feff}').trim();
    if !looks_like_tool_call_json(trimmed) {
        return Ok(EnvelopeMatch::Prose);
    }

    // Models occasionally emit stray tokens on the closing fence line (e.g. "``` 방", "```.",
    // "``` done"). CommonMark does not recognize a fence line with trailing non-whitespace as a
    // closing fence, so web chat renderers swallow it into `<code>`. Parse the first complete JSON
    // value and silently ignore a corrupted closing-fence tail while still rejecting real trailing
    // garbage (such as duplicate JSON objects).
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let value = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Err(ToolParseError::InvalidJson {
                line: e.line(),
                column: e.column(),
                message: e.to_string(),
            });
        }
        None => {
            return Err(ToolParseError::InvalidJson {
                line: 1,
                column: 1,
                message: "EOF while parsing a value".into(),
            });
        }
    };
    let tail = trimmed[stream.byte_offset()..].trim();
    if !tail.is_empty() && !(tail.starts_with("```") || tail.starts_with("~~~")) {
        // Re-parse with strict from_str to preserve exact serde_json trailing-character diagnostics.
        if let Err(e) = serde_json::from_str::<Value>(trimmed) {
            return Err(ToolParseError::InvalidJson {
                line: e.line(),
                column: e.column(),
                message: e.to_string(),
            });
        }
    }

    let Some(obj) = value.as_object() else {
        return Ok(EnvelopeMatch::Prose);
    };
    if obj.len() != 1 || !obj.contains_key("tool_calls") {
        return Ok(EnvelopeMatch::Prose);
    }

    let parsed = extract_calls(value)?;
    match allowed_tools {
        Some(allowed) => {
            let known_count = parsed.iter().filter(|c| allowed.contains(&c.tool)).count();
            if known_count == 0 {
                // None of the tool names exist in the registry -> illustrative prose example.
                Ok(EnvelopeMatch::Prose)
            } else if known_count < parsed.len() {
                let unknown = parsed
                    .iter()
                    .find(|c| !allowed.contains(&c.tool))
                    .map(|c| c.tool.as_str())
                    .unwrap_or("unknown");
                Err(ToolParseError::InvalidSchema(format!(
                    "undeclared tool: {unknown}"
                )))
            } else {
                Ok(EnvelopeMatch::Execute(parsed))
            }
        }
        None => {
            if parsed.iter().all(|c| is_plausible_tool_name(&c.tool)) {
                Ok(EnvelopeMatch::Execute(parsed))
            } else {
                Ok(EnvelopeMatch::Prose)
            }
        }
    }
}

enum StreamFenceProbe {
    Definitely,
    Maybe,
    Not,
}

fn probe_stream_json_tool(buf: &str) -> StreamFenceProbe {
    let s = buf.trim_start().trim_start_matches('\u{feff}').trim_start();
    if s.is_empty() {
        return StreamFenceProbe::Maybe;
    }
    if !s.starts_with('{') {
        return StreamFenceProbe::Not;
    }
    let after_brace = s[1..].trim_start();
    if after_brace.is_empty() {
        return StreamFenceProbe::Maybe;
    }
    const TARGET: &str = "\"tool_calls\"";
    if after_brace.starts_with(TARGET) {
        StreamFenceProbe::Definitely
    } else if TARGET.starts_with(after_brace) {
        StreamFenceProbe::Maybe
    } else {
        StreamFenceProbe::Not
    }
}

/// Display partial model prose without leaking unfinished ```json {"tool_calls": ...} blocks.
/// Ordinary code fences remain visible. Parsing for execution stays strict and separate.
pub fn visible_prose(text: &str) -> String {
    let mut output = String::new();
    let mut fence: Option<(char, usize)> = None;
    let mut pending_json_fence: Option<(char, usize, String, String)> = None;
    let mut hidden_json_fence: Option<(char, usize)> = None;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();

        if let Some((marker, len)) = hidden_json_fence {
            if is_fence_close(trimmed, marker, len) {
                hidden_json_fence = None;
            }
            continue;
        }

        if let Some((marker, len, open_line, mut inner)) = pending_json_fence.take() {
            if is_fence_close(trimmed, marker, len) {
                match probe_stream_json_tool(&inner) {
                    StreamFenceProbe::Definitely => {}
                    StreamFenceProbe::Maybe | StreamFenceProbe::Not => {
                        output.push_str(&open_line);
                        output.push_str(&inner);
                        output.push_str(line);
                    }
                }
                continue;
            }
            inner.push_str(line);
            match probe_stream_json_tool(&inner) {
                StreamFenceProbe::Definitely => {
                    hidden_json_fence = Some((marker, len));
                }
                StreamFenceProbe::Maybe => {
                    pending_json_fence = Some((marker, len, open_line, inner));
                }
                StreamFenceProbe::Not => {
                    output.push_str(&open_line);
                    output.push_str(&inner);
                    fence = Some((marker, len));
                }
            }
            continue;
        }

        if let Some((marker, len)) = fence {
            if is_fence_close(trimmed, marker, len) {
                fence = None;
            }
            output.push_str(line);
            continue;
        }

        if !line.ends_with('\n')
            && ("```json".starts_with(trimmed) || "~~~json".starts_with(trimmed))
        {
            break;
        }
        if let Some((marker, len, info)) = parse_fence_open(trimmed) {
            if is_json_fence_info(info) {
                pending_json_fence = Some((marker, len, line.to_owned(), String::new()));
            } else {
                fence = Some((marker, len));
                output.push_str(line);
            }
            continue;
        }
        output.push_str(line);
    }

    output
}

fn extract_calls(value: Value) -> Result<Vec<ToolCallRequest>, ToolParseError> {
    if let Some(values) = value
        .as_array()
        .or_else(|| value.get("tool_calls").and_then(Value::as_array))
    {
        if values.is_empty() || values.len() > 128 {
            return Err(ToolParseError::InvalidSchema(
                "tool_calls must contain 1..128 calls".into(),
            ));
        }
        let mut result = Vec::new();
        for value in values {
            result.extend(extract_calls(value.clone())?);
        }
        return Ok(result);
    }
    let tool = value["tool"].as_str().ok_or_else(|| {
        ToolParseError::InvalidSchema("tool envelope needs exact tool and args fields".into())
    })?;
    let args = value
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if tool.is_empty() || !args.is_object() {
        return Err(ToolParseError::InvalidSchema(
            "tool name must be nonempty and args must be an object".into(),
        ));
    }
    Ok(vec![ToolCallRequest {
        call_id: None,
        tool: tool.into(),
        args,
    }])
}

struct FencedBlock {
    marker: char,
    len: usize,
    info: String,
    open_line: String,
    inner: String,
}

pub fn parse_with_tools(
    text: &str,
    allowed_tools: Option<&BTreeSet<String>>,
) -> Result<(Vec<ToolCallRequest>, String), ToolParseError> {
    let mut output = String::new();
    let mut fenced: Option<FencedBlock> = None;
    let mut result = Vec::new();

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();

        if let Some(mut block) = fenced.take() {
            if is_fence_close(trimmed, block.marker, block.len) {
                if is_json_fence_info(&block.info) {
                    if let EnvelopeMatch::Execute(parsed) =
                        classify_fenced_json(&block.inner, allowed_tools)?
                    {
                        result.extend(parsed);
                        if result.len() > 128 {
                            return Err(ToolParseError::TooManyCalls);
                        }
                        continue;
                    }
                }
                output.push_str(&block.open_line);
                output.push_str(&block.inner);
                output.push_str(line);
            } else {
                block.inner.push_str(line);
                fenced = Some(block);
            }
            continue;
        }

        if let Some((marker, len, info)) = parse_fence_open(trimmed) {
            fenced = Some(FencedBlock {
                marker,
                len,
                info: info.to_owned(),
                open_line: line.to_owned(),
                inner: String::new(),
            });
        } else {
            output.push_str(line);
        }
    }

    // Handle an unclosed ```json fence at EOF: recover if it holds a valid tool_calls batch,
    // or surface the JSON error so the engine retries.
    if let Some(block) = fenced {
        let mut recovered = false;
        if is_json_fence_info(&block.info) {
            if let EnvelopeMatch::Execute(parsed) =
                classify_fenced_json(&block.inner, allowed_tools)?
            {
                result.extend(parsed);
                if result.len() > 128 {
                    return Err(ToolParseError::TooManyCalls);
                }
                recovered = true;
            }
        }
        if !recovered {
            output.push_str(&block.open_line);
            output.push_str(&block.inner);
        }
    }

    Ok((result, output.trim().into()))
}

pub fn parse(text: &str) -> Result<(Vec<ToolCallRequest>, String), String> {
    parse_with_tools(text, None).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn streaming_prose_hides_partial_tool_calls_and_keeps_code_examples() {
        assert_eq!(visible_prose("Working\n```js"), "Working\n");
        assert_eq!(
            visible_prose("Checking\n```json\n{\"tool_calls\": [{\"tool\":\"read_file\""),
            "Checking\n"
        );
        assert_eq!(
            visible_prose(
                "Checking\n```json\n{\"tool_calls\": [{\"tool\":\"read_file\",\"args\":{}}]}\n```\nDone"
            ),
            "Checking\nDone"
        );
        let normal_json = "Example:\n```json\n{\"name\": \"demo\"}\n```\n";
        assert_eq!(visible_prose(normal_json), normal_json);
        let text_example = "```text\n{\"tool_calls\": []}\n```\n";
        assert_eq!(visible_prose(text_example), text_example);
    }

    #[test]
    fn single_fence_json_tool_calls_parsed_and_examples_ignored() {
        let set = allowed(&["read_file", "run_shell"]);

        let single = "Reading file.\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\"}}]}\n```";
        let (calls, prose) = parse_with_tools(single, Some(&set)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read_file");
        assert_eq!(calls[0].args["path"], "src/main.rs");
        assert_eq!(prose, "Reading file.");

        let batch = "```json\n{\"tool_calls\": [{\"tool\":\"read_file\",\"args\":{\"path\":\"a\"}}, {\"tool\":\"run_shell\",\"args\":{\"command\":\"ls\"}}]}\n```";
        let (calls, prose) = parse_with_tools(batch, Some(&set)).unwrap();
        assert_eq!(calls.len(), 2);
        assert!(prose.is_empty());

        let four_ticks = "````json\n{\"tool_calls\": [{\"tool\":\"read_file\",\"args\":{\"path\":\"a\"}}]}\n````";
        assert_eq!(parse_with_tools(four_ticks, Some(&set)).unwrap().0.len(), 1);

        let tildes =
            "~~~json\n{\"tool_calls\": [{\"tool\":\"read_file\",\"args\":{\"path\":\"a\"}}]}\n~~~";
        assert_eq!(parse_with_tools(tildes, Some(&set)).unwrap().0.len(), 1);

        let example =
            "Format:\n```json\n{\"tool_calls\": [{\"tool\": \"<name>\", \"args\": {}}]}\n```";
        let (calls, prose) = parse_with_tools(example, Some(&set)).unwrap();
        assert!(calls.is_empty());
        assert!(prose.contains("<name>"));

        let unknown_only =
            "```json\n{\"tool_calls\": [{\"tool\": \"not_a_real_tool\", \"args\": {}}]}\n```";
        let (calls, prose) = parse_with_tools(unknown_only, Some(&set)).unwrap();
        assert!(calls.is_empty());
        assert!(prose.contains("not_a_real_tool"));

        let mixed = "```json\n{\"tool_calls\": [{\"tool\":\"read_file\",\"args\":{}}, {\"tool\":\"unknown\",\"args\":{}}]}\n```";
        assert!(matches!(
            parse_with_tools(mixed, Some(&set)),
            Err(ToolParseError::InvalidSchema(_))
        ));
    }

    #[test]
    fn recovers_unclosed_fence_at_eof_and_reports_invalid_json() {
        let set = allowed(&["read_file"]);

        let unclosed_valid =
            "```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"a\"}}]}";
        let (calls, _) = parse_with_tools(unclosed_valid, Some(&set)).unwrap();
        assert_eq!(calls.len(), 1);

        let broken = "```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {oops}]}\n```";
        assert!(matches!(
            parse_with_tools(broken, Some(&set)),
            Err(ToolParseError::InvalidJson { .. })
        ));

        let empty_batch = "```json\n{\"tool_calls\": []}\n```";
        assert!(matches!(
            parse_with_tools(empty_batch, Some(&set)),
            Err(ToolParseError::InvalidSchema(_))
        ));

        let stray_fence_tail = "```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"src/wire.rs\"}}]}\n``` 방\n```";
        let (calls, prose) = parse_with_tools(stray_fence_tail, Some(&set)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read_file");
        assert!(prose.is_empty());

        let dup_json = "```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {}}]}\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {}}]}\n```";
        assert!(matches!(
            parse_with_tools(dup_json, Some(&set)),
            Err(ToolParseError::InvalidJson { .. })
        ));
    }
}
