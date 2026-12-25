use serde_json::json;
use volvoxcode::{domain::*, protocol, store::Store, wire};
#[test]
fn custom_tool_arguments_and_outputs_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let request=wire::responses_request(&json!({"input":"change file","tools":[{"type":"custom","name":"apply_patch","format":{"type":"text"}}]}),&store).unwrap();
    let (text,calls)=protocol::decode("```json\n{\"tool_calls\":[{\"tool\":\"apply_patch\",\"args\":{\"input\":\"*** Begin Patch\\n*** End Patch\"}}]}\n```",&request).unwrap();
    assert_eq!(calls[0].kind, ToolKind::Custom);
    let result = TurnResult {
        session_id: "s".into(),
        text,
        tool_calls: calls,
        artifacts: vec![],
        model: None,
        elapsed_ms: 0,
        usage: None,
        finish_reason: None,
        thoughts: vec![],
        timing: StepTiming::default(),
    };
    let response = wire::responses_result("r", &result);
    assert_eq!(response["output"][0]["type"], "custom_tool_call");
    let request=wire::responses_request(&json!({"input":[response["output"][0].clone(),{"type":"custom_tool_call_output","call_id":response["output"][0]["call_id"],"output":"done"}]}),&store).unwrap();
    assert_eq!(request.messages.len(), 2);
}
#[test]
fn gemini_schema_and_messages_estimates_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let request=wire::gemini_request(&json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"tools":[{"functionDeclarations":[{"name":"read","parameters":{"type":"OBJECT","properties":{"path":{"type":"STRING"}},"required":["path"]}}]}],"toolConfig":{"functionCallingConfig":{"mode":"ANY"}}}),GATEWAY_DEFAULT_MODEL,&store).unwrap();
    assert_eq!(request.model, None);
    protocol::validate(&request).unwrap();
    assert_eq!(request.tool_choice, "required");
    assert_eq!(
        request.tools[0].parameters["properties"]["path"]["type"],
        "string"
    );
    let result = TurnResult {
        session_id: "s".into(),
        text: "hello".into(),
        tool_calls: vec![],
        artifacts: vec![],
        model: None,
        elapsed_ms: 0,
        usage: None,
        finish_reason: None,
        thoughts: vec![],
        timing: StepTiming::default(),
    };
    let message = wire::messages_result("r", &result, 10);
    assert_eq!(message["usage"]["input_tokens"], 10);
    assert!(message["usage"]["output_tokens"].as_u64().unwrap() > 0);
}
#[test]
fn malformed_or_partial_batches_never_execute_partially() {
    let mut request = TurnRequest::text("x");
    request.tools = vec![ToolDefinition {
        kind: ToolKind::Function,
        name: "read".into(),
        description: "".into(),
        parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    }];
    for text in ["```json\n{\"tool_calls\":[{\"tool\":\"read\",\"args\":{\"path\":\"a\"}},{\"tool\":\"unknown\",\"args\":{}}]}\n```","```json\n{\"tool_calls\":[{\"tool\":\"read\",\"args\":{}}]}\n```"]{assert!(protocol::decode(text,&request).is_err());}
}

#[test]
fn previous_response_replays_in_a_new_session_and_respects_account_scope() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut first = TurnRequest::text("first");
    // Persisted runs always carry the account resolved at admission.
    first.account_id = DEFAULT_ACCOUNT_ID.into();
    first.messages.insert(
        0,
        Message {
            role: Role::Developer,
            blocks: vec![Block::Text {
                text: "old instructions".into(),
            }],
        },
    );
    let run = Run {
        id: "run_previous".into(),
        provider: default_provider(),
        state: "completed".into(),
        request: first,
        result: Some(TurnResult {
            session_id: "old-tab".into(),
            text: "answer".into(),
            tool_calls: vec![],
            artifacts: vec![],
            model: None,
            elapsed_ms: 1,
            usage: None,
            finish_reason: None,
            thoughts: vec![],
            timing: StepTiming::default(),
        }),
        error: None,
        created_at: now_ms(),
        updated_at: now_ms(),
    };
    store.put("local", "run", &run.id, &run).unwrap();
    let request = wire::responses_request(
        &json!({"previous_response_id":run.id,"input":"next","instructions":"new instructions"}),
        &store,
    )
    .unwrap();
    assert!(request.session_id.is_none());
    let prompt = protocol::prompt(&request).unwrap();
    assert!(prompt.contains("answer"));
    assert!(prompt.contains("new instructions"));
    assert!(!prompt.contains("old instructions"));
    assert!(wire::responses_request(
        &json!({"account_id":"other","previous_response_id":run.id,"input":"next"}),
        &store
    )
    .is_err());
    let sampled = wire::chat_request(
        &json!({
            "temperature": 0.1,
            "top_p": 0.9,
            "stop": ["END"],
            "response_format": {"type": "json_object"},
            "messages": []
        }),
        &store,
    )
    .unwrap();
    assert_eq!(sampled.temperature, Some(0.1));
    assert_eq!(sampled.top_p, Some(0.9));
    assert_eq!(sampled.stop, vec!["END".to_string()]);
    assert_eq!(
        sampled.response_format,
        Some(json!({"type": "json_object"}))
    );
    assert_eq!(
        wire::chat_request(&json!({"logprobs": true, "messages": []}), &store)
            .unwrap_err()
            .code,
        ErrorCode::UnsupportedCapability
    );
}

#[test]
fn chat_sse_finish_chunks_fallback_to_gateway_default_model() {
    let mut stream = wire::SseStream::new(wire::WireFormat::Chat, "run_1".into());
    let delta_frames = stream.push_text_delta("hel", false);
    assert_eq!(delta_frames.len(), 1);
    let delta_json: serde_json::Value = serde_json::from_str(&delta_frames[0].data).unwrap();
    assert_eq!(delta_json["model"], GATEWAY_DEFAULT_MODEL);

    let result = TurnResult {
        session_id: "s1".into(),
        text: "hello".into(),
        tool_calls: vec![],
        artifacts: vec![],
        model: None,
        elapsed_ms: 5,
        usage: None,
        finish_reason: None,
        thoughts: vec![],
        timing: StepTiming::default(),
    };
    let finish_frames = stream.finish(&result, 10);
    assert_eq!(finish_frames.len(), 3);
    for frame in &finish_frames[..2] {
        let chunk: serde_json::Value = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(chunk["model"], GATEWAY_DEFAULT_MODEL);
    }
    assert_eq!(finish_frames[2].data, "[DONE]");
}

#[test]
fn sse_finish_does_not_fail_when_web_stream_prefix_drifts() {
    let mut chat = wire::SseStream::new(wire::WireFormat::Chat, "run_drift_chat".into());
    let _ = chat.push_text_delta("Hello world\n```\nlet x = 1;", false);
    let result = TurnResult {
        session_id: "s1".into(),
        text: "**Hello** world\n```rust\nlet x = 1;\nlet y = 2;\n```".into(),
        tool_calls: vec![],
        artifacts: vec![],
        model: Some("Pro".into()),
        elapsed_ms: 5,
        usage: None,
        finish_reason: None,
        thoughts: vec![],
        timing: StepTiming::default(),
    };
    let frames = chat.finish(&result, 10);
    assert!(
        frames.iter().all(|f| f.event.as_deref() != Some("error")),
        "prefix drift must not emit an SSE error frame: {frames:?}"
    );
    let first: serde_json::Value = serde_json::from_str(&frames[0].data).unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "\nlet y = 2;\n```");
    assert_eq!(frames.last().unwrap().data, "[DONE]");

    let mut resp = wire::SseStream::new(wire::WireFormat::Responses, "run_drift_resp".into());
    let _ = resp.push_text_delta("Hello world\n```\nlet x = 1;", false);
    let resp_frames = resp.finish(&result, 10);
    assert!(
        resp_frames
            .iter()
            .all(|f| f.event.as_deref() != Some("error")),
        "Responses SSE must not fail on prefix drift: {resp_frames:?}"
    );
    assert!(resp_frames
        .iter()
        .any(|f| f.event.as_deref() == Some("response.completed")));
}

#[test]
fn wire_formats_preserve_length_finish_reason() {
    let result = TurnResult {
        session_id: "s1".into(),
        text: "PARTIAL answer".into(),
        tool_calls: vec![],
        artifacts: vec![],
        model: Some("test-model".into()),
        elapsed_ms: 5,
        usage: None,
        finish_reason: Some("length".into()),
        thoughts: vec![],
        timing: StepTiming::default(),
    };

    // 1. OpenAI Chat Completions SSE
    let mut chat_sse = wire::SseStream::new(wire::WireFormat::Chat, "run_len_chat".into());
    let chat_frames = chat_sse.finish(&result, 10);
    let final_chat_chunk: serde_json::Value = serde_json::from_str(&chat_frames[1].data).unwrap();
    assert_eq!(final_chat_chunk["choices"][0]["finish_reason"], "length");

    // 2. OpenAI Responses (non-stream + SSE)
    let resp_json = wire::responses_result("run_len_resp", &result);
    assert_eq!(resp_json["status"], "incomplete");
    assert_eq!(
        resp_json["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    let mut resp_sse = wire::SseStream::new(wire::WireFormat::Responses, "run_len_resp".into());
    let resp_frames = resp_sse.finish(&result, 10);
    assert!(resp_frames
        .iter()
        .any(|f| f.event.as_deref() == Some("response.incomplete")));
    assert!(resp_frames
        .iter()
        .all(|f| f.event.as_deref() != Some("response.completed")));

    // 3. Anthropic Messages (non-stream + SSE)
    let msg_json = wire::messages_result("run_len_msg", &result, 10);
    assert_eq!(msg_json["stop_reason"], "max_tokens");
    let mut msg_sse = wire::SseStream::new(wire::WireFormat::Messages, "run_len_msg".into());
    let msg_frames = msg_sse.finish(&result, 10);
    let delta_frame = msg_frames
        .iter()
        .find(|f| f.event.as_deref() == Some("message_delta"))
        .unwrap();
    let delta_json: serde_json::Value = serde_json::from_str(&delta_frame.data).unwrap();
    assert_eq!(delta_json["delta"]["stop_reason"], "max_tokens");

    // 4. Gemini
    let gem_json = wire::gemini_result(&result);
    assert_eq!(gem_json["candidates"][0]["finishReason"], "MAX_TOKENS");
}
