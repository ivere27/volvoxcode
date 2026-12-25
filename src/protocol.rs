//! Shared prompt/tool codec. Wire protocols convert into domain objects first.
use crate::domain::*;

pub fn validate(request: &TurnRequest) -> Result<()> {
    if request.messages.is_empty() {
        return Err(ServiceError::invalid("messages must not be empty"));
    }
    if request.reuse_scope.as_ref().is_some_and(|s| {
        s.is_empty()
            || s.len() > 128
            || !s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }) {
        return Err(ServiceError::invalid("invalid reuse scope"));
    }
    if request.timeout_secs > 7200 {
        return Err(ServiceError::invalid(
            "timeout_secs must be 0 (unlimited) or 1..=7200",
        ));
    }
    if request.first_byte_timeout_secs.is_some_and(|v| v > 7200) {
        return Err(ServiceError::invalid(
            "first_byte_timeout_secs must be 0 (unlimited) or 1..=7200",
        ));
    }
    if request.tools.len() > 128 || request.artifacts.len() > crate::input::MAX_FILES {
        return Err(ServiceError::invalid("too many tools or artifacts"));
    }
    if !request.tool_choice.is_supported() {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "validate",
            "unsupported tool_choice",
        ));
    }
    if request.tools.is_empty() && request.tool_choice.requires_declared_tools() {
        return Err(ServiceError::invalid("tool_choice requires declared tools"));
    }
    let mut names = std::collections::HashSet::new();
    for tool in &request.tools {
        if tool.name.is_empty() || tool.name.len() > 128 || !names.insert(tool.name.as_str()) {
            return Err(ServiceError::invalid("invalid or duplicate tool name"));
        }
        // schema::validate also rejects external $ref pointers in the same traversal.
        crate::schema::validate(&tool.parameters)
            .map_err(|e| ServiceError::invalid(format!("invalid tool schema: {e}")))?;
    }
    if serde_json::to_vec(request)
        .map_err(ServiceError::storage)?
        .len()
        > 1024 * 1024
    {
        return Err(ServiceError::invalid(
            "request exceeds 1 MiB; use artifacts for bulk data",
        ));
    }
    if let Some(name) = request.tool_choice.function_name() {
        if !names.contains(name) {
            return Err(ServiceError::invalid(
                "tool_choice names an undeclared tool",
            ));
        }
    }
    if request.output_token_hint == Some(0) {
        return Err(ServiceError::invalid("output token hint must be positive"));
    }
    if let Some(temp) = request.temperature {
        if !temp.is_finite() || !(0.0..=2.0).contains(&temp) {
            return Err(ServiceError::invalid(
                "temperature must be between 0.0 and 2.0",
            ));
        }
    }
    if let Some(top_p) = request.top_p {
        if !top_p.is_finite() || top_p <= 0.0 || top_p > 1.0 {
            return Err(ServiceError::invalid("top_p must be in (0.0, 1.0]"));
        }
    }
    if request.stop.len() > 16 || request.stop.iter().any(|s| s.is_empty()) {
        return Err(ServiceError::invalid(
            "stop must contain 1..=16 non-empty strings",
        ));
    }
    if let Some(fmt) = &request.response_format {
        if !fmt.is_object() {
            return Err(ServiceError::invalid(
                "response_format must be a JSON object",
            ));
        }
    }
    Ok(())
}

pub fn prompt(request: &TurnRequest) -> Result<String> {
    validate(request)?;
    let mut output = String::new();
    if request.generate_image {
        output.push_str("Generate or edit an image for the following request. Return the generated image, not instructions for drawing it.\n");
    }
    if let Some(limit) = request.output_token_hint {
        output.push_str(&format!("Keep the response within approximately {limit} tokens. This is a response budget hint.\n"));
    }
    if !request.parallel_tool_calls {
        output.push_str("Request at most one client tool per response.\n");
    }
    if !request.tools.is_empty() && !request.omit_tool_contract {
        output.push_str(crate::tools::codec::INSTRUCTIONS);
        output.push_str(&format!(
            "Tool choice constraint: {}\nTool definitions: {}\n",
            request.tool_choice,
            serde_json::to_string(&request.tools).map_err(ServiceError::storage)?
        ));
    }
    let plain_single_user = output.is_empty()
        && request.messages.len() == 1
        && matches!(request.messages[0].role, Role::User)
        && request.messages[0]
            .blocks
            .iter()
            .all(|block| matches!(block, Block::Text { .. } | Block::Artifact { .. }));
    if plain_single_user {
        for (idx, block) in request.messages[0].blocks.iter().enumerate() {
            if idx > 0 {
                output.push('\n');
            }
            match block {
                Block::Text { text } => output.push_str(text),
                Block::Artifact { artifact_id } => {
                    output.push_str(&format!("[attachment {artifact_id}]"))
                }
                Block::Thought { .. } | Block::ToolCall { .. } | Block::ToolResult { .. } => {
                    unreachable!()
                }
            }
        }
    } else {
        for message in &request.messages {
            output.push_str(&format!("\n[{:?}]\n", message.role));
            for block in &message.blocks {
                match block {
                    Block::Text { text } => output.push_str(text),
                    Block::Thought { .. } => continue,
                    Block::ToolCall { call } => output.push_str(&format!(
                        "[previous tool call] {}",
                        serde_json::to_string(call).map_err(ServiceError::storage)?
                    )),
                    Block::ToolResult { call_id, content } => {
                        output.push_str(&format!("[TOOL_RESULT id={call_id}]\n{content}"))
                    }
                    Block::Artifact { artifact_id } => {
                        output.push_str(&format!("[attachment {artifact_id}]"))
                    }
                }
                output.push('\n');
            }
        }
    }
    if output.chars().count() > 100_000 {
        return Err(ServiceError::invalid(
            "context budget exceeded; compact history or read smaller ranges",
        ));
    }
    Ok(output)
}

pub fn decode(text: &str, request: &TurnRequest) -> Result<(String, Vec<ToolCall>)> {
    if request.tools.is_empty() {
        return Ok((text.to_owned(), vec![]));
    }
    let allowed: std::collections::BTreeSet<String> =
        request.tools.iter().map(|s| s.name.clone()).collect();
    let (raw, clean) = crate::tools::codec::parse_with_tools(text, Some(&allowed))
        .map_err(|e| ServiceError::new(ErrorCode::ToolProtocolInvalid, "decode", e.to_string()))?;
    let mut calls = Vec::new();
    for call in raw {
        let spec = request
            .tools
            .iter()
            .find(|s| s.name == call.tool)
            .ok_or_else(|| {
                ServiceError::new(
                    ErrorCode::ToolProtocolInvalid,
                    "decode",
                    format!("undeclared tool: {}", call.tool),
                )
            })?;
        let valid =
            crate::schema::is_valid(&spec.parameters, &call.args).map_err(ServiceError::storage)?;
        if !valid {
            return Err(ServiceError::new(
                ErrorCode::ToolProtocolInvalid,
                "decode",
                format!("arguments do not match schema: {}", call.tool),
            ));
        }
        calls.push(ToolCall {
            kind: spec.kind,
            id: id("call"),
            name: call.tool,
            arguments: call.args,
        });
    }
    let invalid = (!request.parallel_tool_calls && calls.len() > 1)
        || match &request.tool_choice {
            ToolChoice::None => !calls.is_empty(),
            ToolChoice::Required => calls.is_empty(),
            ToolChoice::Function { name } => {
                calls.is_empty() || calls.iter().any(|c| c.name != *name)
            }
            ToolChoice::Unspecified | ToolChoice::Auto => false,
            ToolChoice::Unsupported(_) => true,
        };
    if invalid {
        return Err(ServiceError::new(
            ErrorCode::ToolProtocolInvalid,
            "decode",
            "tool_choice constraint was not met",
        ));
    }
    Ok((clean, calls))
}

pub fn openai_result(run_id: &str, result: &TurnResult) -> serde_json::Value {
    let calls:Vec<_>=result.tool_calls.iter().map(|c|serde_json::json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments.to_string()}})).collect();
    let mut message = serde_json::json!({"role":"assistant","content":result.text});
    if !calls.is_empty() {
        message["tool_calls"] = serde_json::json!(calls);
    }
    serde_json::json!({"id":run_id,"object":"chat.completion","created":now_ms()/1000,
        "model":result.model.as_deref().unwrap_or(GATEWAY_DEFAULT_MODEL),"choices":[{"index":0,"message":message,
        "finish_reason":result.finish_reason.as_deref().unwrap_or(if calls.is_empty(){"stop"}else{"tool_calls"})}],"usage":null})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_single_user_prompt_omits_role_header() {
        let req = TurnRequest::text("안녕\n리뷰 부탁해");
        let rendered = prompt(&req).unwrap();
        assert_eq!(rendered, "안녕\n리뷰 부탁해");
        assert!(!rendered.contains("[User]"));
    }

    #[test]
    fn plain_single_user_with_multiple_blocks_omits_role_header() {
        let mut req = TurnRequest::text("이 파일 봐줘");
        req.messages[0].blocks.push(Block::Artifact {
            artifact_id: "art-1".into(),
        });
        let rendered = prompt(&req).unwrap();
        assert_eq!(rendered, "이 파일 봐줘\n[attachment art-1]");
        assert!(!rendered.contains("[User]"));
    }

    #[test]
    fn multi_message_prompt_preserves_role_headers() {
        let mut req = TurnRequest::text("hello");
        req.messages.insert(
            0,
            Message {
                role: Role::System,
                blocks: vec![Block::Text {
                    text: "be concise".into(),
                }],
            },
        );
        let rendered = prompt(&req).unwrap();
        assert_eq!(rendered, "\n[System]\nbe concise\n\n[User]\nhello\n");
    }

    #[test]
    fn preamble_or_tools_preserve_user_role_header() {
        let mut img_req = TurnRequest::text("a cat");
        img_req.generate_image = true;
        let rendered_img = prompt(&img_req).unwrap();
        assert!(rendered_img.contains("\n[User]\na cat\n"));

        let mut tool_req = TurnRequest::text("read main.rs");
        tool_req.tools.push(ToolDefinition {
            kind: ToolKind::Function,
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({"type": "object", "properties": {}}),
        });
        let rendered_tool = prompt(&tool_req).unwrap();
        assert!(rendered_tool.contains("\n[User]\nread main.rs\n"));

        // When tool contract is omitted on a resumed turn with a single user delta, omit [User].
        tool_req.omit_tool_contract = true;
        assert_eq!(prompt(&tool_req).unwrap(), "read main.rs");
    }

    #[test]
    fn non_user_or_tool_result_single_message_preserves_role_header() {
        let mut req = TurnRequest::text("");
        req.messages = vec![Message {
            role: Role::Tool,
            blocks: vec![Block::ToolResult {
                call_id: "c1".into(),
                content: "ok".into(),
            }],
        }];
        let rendered = prompt(&req).unwrap();
        assert_eq!(rendered, "\n[Tool]\n[TOOL_RESULT id=c1]\nok\n");
    }

    #[test]
    fn plain_single_user_still_enforces_context_budget() {
        let req = TurnRequest::text("x".repeat(100_001));
        assert!(prompt(&req).is_err());
    }

    #[test]
    fn validate_accepts_unlimited_and_long_timeouts_up_to_7200() {
        for secs in [0u64, 1, 300, 1800, 7200] {
            let mut req = TurnRequest::text("hi");
            req.timeout_secs = secs;
            req.first_byte_timeout_secs = Some(secs);
            validate(&req).unwrap_or_else(|e| panic!("secs={secs} should be valid: {e}"));
        }
        let mut too_long = TurnRequest::text("hi");
        too_long.timeout_secs = 7201;
        assert!(validate(&too_long).is_err());

        let mut fb_too_long = TurnRequest::text("hi");
        fb_too_long.timeout_secs = 300;
        fb_too_long.first_byte_timeout_secs = Some(7201);
        assert!(validate(&fb_too_long).is_err());
    }

    #[test]
    fn openai_result_preserves_length_finish_reason() {
        let result = TurnResult {
            session_id: "s1".into(),
            text: "partial".into(),
            tool_calls: Vec::new(),
            artifacts: Vec::new(),
            model: Some("gpt-test".into()),
            elapsed_ms: 10,
            usage: None,
            finish_reason: Some("length".into()),
            thoughts: Vec::new(),
            timing: StepTiming::default(),
        };
        let val = openai_result("run_1", &result);
        assert_eq!(val["choices"][0]["finish_reason"], "length");
    }
}
