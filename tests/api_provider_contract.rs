use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
    routing::any,
    Router,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;
use volvoxcode::{
    agent::CancelToken,
    domain::*,
    provider::{
        api::openai_compat::OpenAiCompatProvider,
        manifest::{OpenAiCompatConfig, OpenAiCompatDialect, ProviderManifest},
        Provider, ProviderContext,
    },
    rpc::{client::RpcClient, codec, host::Host, pb},
    secrets::SecretStore,
    store::Store,
};

#[derive(Clone, Debug)]
struct CapturedReq {
    #[allow(dead_code)]
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

type HandlerFn = Arc<dyn Fn(&CapturedReq) -> Response + Send + Sync>;

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedReq>>>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

fn spawn_mock_server(handler: HandlerFn) -> MockServer {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reqs_clone = requests.clone();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel::<String>();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            #[derive(Clone)]
            struct AppState {
                reqs: Arc<Mutex<Vec<CapturedReq>>>,
                handler: HandlerFn,
            }
            async fn handle(
                State(state): State<AppState>,
                method: Method,
                uri: Uri,
                headers: HeaderMap,
                body: axum::body::Bytes,
            ) -> Response {
                let mut hdrs = BTreeMap::new();
                for (k, v) in headers.iter() {
                    if let Ok(val) = v.to_str() {
                        hdrs.insert(k.as_str().to_ascii_lowercase(), val.to_owned());
                    }
                }
                let parsed_body = if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap_or(Value::Null)
                };
                let captured = CapturedReq {
                    method: method.to_string(),
                    path: uri.path().to_owned(),
                    headers: hdrs,
                    body: parsed_body,
                };
                state.reqs.lock().unwrap().push(captured.clone());
                (state.handler)(&captured)
            }

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            addr_tx.send(format!("http://{addr}/v1")).unwrap();
            let app = Router::new()
                .route("/{*rest}", any(handle))
                .with_state(AppState {
                    reqs: reqs_clone,
                    handler,
                });
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
    });

    let base_url = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    MockServer {
        base_url,
        requests,
        _shutdown: tx,
    }
}

fn sse_response(chunks: Vec<Value>) -> Response {
    let mut payload = String::new();
    for c in chunks {
        payload.push_str("data: ");
        payload.push_str(&c.to_string());
        payload.push_str("\n\n");
    }
    payload.push_str("data: [DONE]\n\n");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from(payload))
        .unwrap()
}

fn json_response(status: StatusCode, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn openai_provider_req(
    id: &str,
    base_url: &str,
    preset: Option<&str>,
    auth_mode: pb::AuthMode,
    default_model: Option<&str>,
) -> pb::ProviderSpec {
    pb::ProviderSpec {
        id: id.into(),
        name: format!("Test {id}"),
        version: "v1".into(),
        default_model: default_model.map(str::to_owned),
        capabilities: Some(pb::ProviderCapabilities {
            streaming: true,
            native_tools: true,
            vision: true,
            file_uploads: true,
            ..Default::default()
        }),
        config: Some(pb::provider_spec::Config::OpenaiCompat(
            pb::OpenAiCompatConfig {
                base_url: base_url.into(),
                preset: preset.map(str::to_owned),
                auth_mode: auth_mode as i32,
                static_models: vec!["fallback-model".into()],
                ..Default::default()
            },
        )),
    }
}

async fn wait_turn_done(client: &RpcClient, run_id: &str) -> pb::Turn {
    let mut last_state = String::new();
    for _ in 0..500 {
        let turn = client
            .get_turn(pb::TurnRef {
                id: run_id.to_owned(),
            })
            .await
            .unwrap();
        last_state = turn.state.clone();
        if matches!(
            turn.state.as_str(),
            "completed" | "failed" | "cancelled" | "awaiting_human"
        ) {
            return turn;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("turn {run_id} did not finish in time (last state: {last_state})");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_thinking_relay_and_token_usage_aggregation() {
    let srv = spawn_mock_server(Arc::new(|req| {
        if req.path == "/v1/models" {
            return json_response(
                StatusCode::OK,
                json!({"data": [{"id": "qwen-test"}, {"id": "qwen-2"}]}),
            );
        }
        sse_response(vec![
            json!({
                "id": "chatcmpl-1",
                "model": "qwen-test",
                "choices": [{"index": 0, "delta": {"reasoning_content": "step1 "}}]
            }),
            json!({
                "id": "chatcmpl-1",
                "model": "qwen-test",
                "choices": [{"index": 0, "delta": {"content": "Hello "}}]
            }),
            json!({
                "id": "chatcmpl-1",
                "model": "qwen-test",
                "choices": [{"index": 0, "delta": {"content": "world!"}, "finish_reason": "stop"}]
            }),
            json!({
                "id": "chatcmpl-1",
                "model": "qwen-test",
                "choices": [],
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 45,
                    "total_tokens": 165,
                    "prompt_cache_hit_tokens": 80,
                    "completion_tokens_details": {"reasoning_tokens": 15}
                }
            }),
        ])
    }));

    let dir = tempfile::tempdir().unwrap();
    let host = Host::provider(dir.path()).unwrap();
    let client = RpcClient::embedded(host, tokio::runtime::Handle::current()).unwrap();

    let info = client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(openai_provider_req(
                "strata",
                &srv.base_url,
                Some("local"),
                pb::AuthMode::Optional,
                Some("qwen-test"),
            )),
            ensure_default_account: true,
            initial_credentials: None,
            set_active: true,
        })
        .await
        .unwrap();
    assert_eq!(info.transport, pb::ProviderTransport::Api as i32);

    let status = client.get_status(pb::Empty {}).await.unwrap();
    let acct_id = status.active_account_id.unwrap();

    let created = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("say hi".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 30,
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_turn_done(&client, &created.id).await;
    assert_eq!(done.state, "completed", "{:?}", done.error);
    let result = done.result.unwrap();
    assert_eq!(result.text, "Hello world!");
    let thought_text: String = result
        .thoughts
        .iter()
        .filter_map(|b| match &b.kind {
            Some(pb::thought_block::Kind::Plain(p)) => Some(p.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thought_text, "step1 ");
    let usage = result.usage.unwrap();
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 45);
    assert_eq!(usage.cached_tokens, Some(80));
    assert_eq!(usage.reasoning_tokens, Some(15));

    // Verify Relay preserved thought_delta and text_delta events
    let events = client
        .read_turn_events(pb::TurnEventCursor {
            turn_id: created.id.clone(),
            after: 0,
        })
        .await
        .unwrap()
        .events;
    let thinking_text: String = events
        .iter()
        .filter(|e| e.kind == "thought_delta")
        .filter_map(|e| serde_json::from_str::<Value>(&e.data_json).ok())
        .filter_map(|v| v["text"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(thinking_text, "step1 ");
    let streamed_text: String = events
        .iter()
        .filter(|e| e.kind == "text_delta")
        .filter_map(|e| serde_json::from_str::<Value>(&e.data_json).ok())
        .filter_map(|v| v["text"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(streamed_text, "Hello world!");

    // Verify PlatformService/GetUsage aggregates real token counts from run_stats
    let platform_usage = client.get_usage(pb::Empty {}).await.unwrap();
    assert_eq!(platform_usage.input_tokens, Some(120));
    assert_eq!(platform_usage.output_tokens, Some(45));
    assert_eq!(platform_usage.cached_tokens, Some(80));
    assert_eq!(platform_usage.reasoning_tokens, Some(15));

    // Zero Chrome/CDP profiles allocated on API accounts!
    let accounts = client.list_accounts(pb::Empty {}).await.unwrap().accounts;
    assert!(
        accounts
            .iter()
            .filter(|a| a.provider == "strata")
            .all(|a| a.browser.is_none()),
        "API provider must not allocate Chrome/CDP profile: {accounts:?}"
    );

    client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiturn_history_deepseek_same_turn_reasoning_and_tool_calls() {
    let turn_counter = Arc::new(Mutex::new(0usize));
    let tc_srv = turn_counter.clone();
    let srv = spawn_mock_server(Arc::new(move |_req| {
        let mut n = tc_srv.lock().unwrap();
        *n += 1;
        match *n {
            1 => sse_response(vec![
                json!({
                    "model": "deepseek-reasoner",
                    "choices": [{"index": 0, "delta": {"reasoning_content": "thinking step 1"}}]
                }),
                json!({
                    "model": "deepseek-reasoner",
                    "choices": [{"index": 0, "delta": {"tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "ping", "arguments": ""}}]}}]
                }),
                json!({
                    "model": "deepseek-reasoner",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                }),
            ]),
            2 => sse_response(vec![json!({
                "model": "deepseek-reasoner",
                "choices": [{"index": 0, "delta": {"content": "pong"}, "finish_reason": "stop"}]
            })]),
            _ => sse_response(vec![json!({
                "model": "deepseek-reasoner",
                "choices": [{"index": 0, "delta": {"content": "turn 2 ok"}, "finish_reason": "stop"}]
            })]),
        }
    }));

    let dir = tempfile::tempdir().unwrap();
    let host = Host::provider(dir.path()).unwrap();
    let client = RpcClient::embedded(host, tokio::runtime::Handle::current()).unwrap();

    client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(openai_provider_req(
                "deepseek",
                &srv.base_url,
                Some("deepseek"),
                pb::AuthMode::ApiKey,
                Some("deepseek-reasoner"),
            )),
            ensure_default_account: true,
            initial_credentials: Some(pb::AccountCredentials {
                api_key: Some("sk-deepseek-secret-123".into()),
                ..Default::default()
            }),
            set_active: true,
        })
        .await
        .unwrap();

    let status = client.get_status(pb::Empty {}).await.unwrap();
    let acct_id = status.active_account_id.unwrap();

    // Turn 1: User asks, assistant returns reasoning + tool_call (omitted index, empty arguments -> {})
    let r1 = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("run ping".into())),
                }],
            }],
            tools: vec![pb::ToolDefinition {
                kind: "function".into(),
                name: "ping".into(),
                description: "ping".into(),
                parameters_json: "{}".into(),
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 30,
            ..Default::default()
        })
        .await
        .unwrap();
    let t1 = wait_turn_done(&client, &r1.id).await;
    assert_eq!(t1.state, "completed", "{:?}", t1.error);
    let res1 = t1.result.unwrap();
    assert_eq!(res1.tool_calls.len(), 1);
    assert_eq!(res1.tool_calls[0].name, "ping");
    assert_eq!(res1.tool_calls[0].arguments_json, "{}");
    let session_id = res1.provider_session_id.clone();

    // Turn 2: ToolResult in the same user turn -> MUST replay reasoning_content on assistant message!
    let r2 = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            provider_session_id: Some(session_id.clone()),
            messages: vec![pb::Message {
                role: "tool".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::ToolResult(pb::ToolResult {
                        call_id: "call_1".into(),
                        content: "ok".into(),
                    })),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 30,
            ..Default::default()
        })
        .await
        .unwrap();
    let t2 = wait_turn_done(&client, &r2.id).await;
    assert_eq!(t2.state, "completed", "{:?}", t2.error);

    // Turn 3: New user message -> MUST strip reasoning_content from previous completed user turn!
    let r3 = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            provider_session_id: Some(session_id.clone()),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("next question".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 30,
            ..Default::default()
        })
        .await
        .unwrap();
    let t3 = wait_turn_done(&client, &r3.id).await;
    assert_eq!(t3.state, "completed", "{:?}", t3.error);

    {
        let reqs = srv.requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        // Req 2 (same turn) has reasoning_content on assistant message
        let req2_msgs = reqs[1].body["messages"].as_array().unwrap();
        assert!(req2_msgs
            .iter()
            .any(|m| m["role"] == "assistant" && m["reasoning_content"] == "thinking step 1"));
        // Req 3 (new user turn) stripped reasoning_content from previous turn
        let req3_msgs = reqs[2].body["messages"].as_array().unwrap();
        assert!(!req3_msgs
            .iter()
            .any(|m| m.get("reasoning_content").is_some()));
    }

    client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_mapping_401_429_500_and_models_fallback() {
    let mode = Arc::new(Mutex::new("models_404"));
    let mode_srv = mode.clone();
    let srv = spawn_mock_server(Arc::new(move |req| {
        let m = *mode_srv.lock().unwrap();
        if req.path == "/v1/models" {
            if m == "models_404" {
                return json_response(StatusCode::NOT_FOUND, json!({"error": "not found"}));
            }
            return json_response(StatusCode::OK, json!({"data": [{"id": "live-model"}]}));
        }
        match m {
            "401" => json_response(
                StatusCode::UNAUTHORIZED,
                json!({"error": {"message": "bad key"}}),
            ),
            "429" => Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", "0")
                .body(Body::from(r#"{"error":"rate limit"}"#))
                .unwrap(),
            "500" => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "boom"})),
            _ => sse_response(vec![json!({
                "model": "live-model",
                "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
            })]),
        }
    }));

    let dir = tempfile::tempdir().unwrap();
    let host = Host::provider(dir.path()).unwrap();
    let client = RpcClient::embedded(host, tokio::runtime::Handle::current()).unwrap();

    client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(openai_provider_req(
                "local-err",
                &srv.base_url,
                Some("local"),
                pb::AuthMode::Optional,
                None,
            )),
            ensure_default_account: true,
            initial_credentials: None,
            set_active: true,
        })
        .await
        .unwrap();
    let acct_id = client
        .get_status(pb::Empty {})
        .await
        .unwrap()
        .active_account_id
        .unwrap();

    // 1. /v1/models 404 falls back to static_models
    let catalog = client
        .refresh_catalog(pb::AccountRef {
            account_id: acct_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(catalog.models.len(), 1);
    assert_eq!(catalog.models[0].mode_id, "fallback-model");

    // 2. 500 keeps account ready (not adapter_error) and session Ready/Closed (not OutcomeUnknown)
    *mode.lock().unwrap() = "500";
    let r500 = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("hi".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let t500 = wait_turn_done(&client, &r500.id).await;
    assert_eq!(t500.state, "failed");
    assert_eq!(
        t500.error.as_ref().unwrap().code,
        pb::ErrorCode::TransportDisconnected as i32
    );
    let accts = client.list_accounts(pb::Empty {}).await.unwrap().accounts;
    assert_eq!(
        accts.iter().find(|a| a.id == acct_id).unwrap().state,
        "ready"
    );

    // 3. 429 does NOT permanently lock account as cooling_down
    *mode.lock().unwrap() = "429";
    let r429 = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("hi".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let t429 = wait_turn_done(&client, &r429.id).await;
    assert_eq!(t429.state, "failed");
    let accts = client.list_accounts(pb::Empty {}).await.unwrap().accounts;
    assert_eq!(
        accts.iter().find(|a| a.id == acct_id).unwrap().state,
        "ready"
    );

    // 4. 401 marks account auth_required
    *mode.lock().unwrap() = "401";
    let r401 = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("hi".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let t401 = wait_turn_done(&client, &r401.id).await;
    assert_eq!(t401.state, "awaiting_human");
    assert_eq!(
        t401.error.as_ref().unwrap().code,
        pb::ErrorCode::AuthRequired as i32
    );
    let accts = client.list_accounts(pb::Empty {}).await.unwrap().accounts;
    assert_eq!(
        accts.iter().find(|a| a.id == acct_id).unwrap().state,
        "auth_required"
    );

    client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upsert_hotswap_multi_account_unregister_cascade_and_security_invariants() {
    let srv1 = spawn_mock_server(Arc::new(|req| {
        if req.path == "/v1/models" {
            return json_response(StatusCode::OK, json!({"data": [{"id": "m1"}]}));
        }
        sse_response(vec![json!({
            "model": "m1",
            "choices": [{"index": 0, "delta": {"content": "from-srv1"}, "finish_reason": "stop"}]
        })])
    }));
    let srv2 = spawn_mock_server(Arc::new(|req| {
        if req.path == "/v1/models" {
            return json_response(StatusCode::OK, json!({"data": [{"id": "m2"}]}));
        }
        sse_response(vec![json!({
            "model": "m2",
            "choices": [{"index": 0, "delta": {"content": "from-srv2"}, "finish_reason": "stop"}]
        })])
    }));

    let dir = tempfile::tempdir().unwrap();
    let host = Host::provider(dir.path()).unwrap();
    let client = RpcClient::embedded(host, tokio::runtime::Handle::current()).unwrap();

    let secret_key_a = "sk-super-secret-alpha-999";
    let secret_hdr_b = "secret-header-beta-888";

    client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(openai_provider_req(
                "multi",
                &srv1.base_url,
                Some("local"),
                pb::AuthMode::ApiKey,
                Some("m1"),
            )),
            ensure_default_account: true,
            initial_credentials: Some(pb::AccountCredentials {
                api_key: Some(secret_key_a.into()),
                ..Default::default()
            }),
            set_active: true,
        })
        .await
        .unwrap();

    // TestProvider succeeds
    let test_res = client
        .test_provider(pb::TestProviderRequest {
            target: Some(pb::test_provider_request::Target::ProviderId(
                "multi".into(),
            )),
            account_id: None,
        })
        .await
        .unwrap();
    assert!(test_res.ok, "{}", test_res.detail);
    assert_eq!(test_res.discovered_models, vec!["m1"]);

    // Add second account with distinct key + header
    let acct_b = client
        .upsert_account(pb::UpsertAccountRequest {
            id: Some("multi-bob".into()),
            provider: "multi".into(),
            label: Some("bob".into()),
            identity: None,
            credentials: Some(pb::AccountCredentials {
                api_key: Some("sk-bob-secret-777".into()),
                headers: [("X-Custom-Secret".into(), secret_hdr_b.into())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            set_active: false,
        })
        .await
        .unwrap();
    assert!(acct_b.credentials_configured);
    assert_eq!(acct_b.header_names, vec!["X-Custom-Secret"]);

    // Browser-only RPCs return UnsupportedCapability on API accounts/providers
    let login_err = client
        .open_login(pb::AccountRef {
            account_id: acct_b.id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(login_err.code, ErrorCode::UnsupportedCapability);
    let api_usage = client
        .get_account_usage(pb::AccountRef {
            account_id: acct_b.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(api_usage.account_id, acct_b.id);
    assert_eq!(api_usage.provider_id, "multi");
    assert!(matches!(
        api_usage.quota,
        Some(pb::account_usage::Quota::Api(_))
    ));

    // Hot-swap provider URL to srv2
    client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(openai_provider_req(
                "multi",
                &srv2.base_url,
                Some("local"),
                pb::AuthMode::ApiKey,
                Some("m2"),
            )),
            ensure_default_account: false,
            initial_credentials: None,
            set_active: false,
        })
        .await
        .unwrap();

    let r_b = client
        .create_turn(pb::TurnRequest {
            account_id: acct_b.id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("ping".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let t_b = wait_turn_done(&client, &r_b.id).await;
    assert_eq!(t_b.state, "completed", "{:?}", t_b.error);
    assert_eq!(t_b.result.unwrap().text, "from-srv2");

    // Verify srv2 received Bob's key and custom header
    {
        let srv2_reqs = srv2.requests.lock().unwrap();
        let last_hdrs = &srv2_reqs.last().unwrap().headers;
        assert_eq!(
            last_hdrs.get("authorization").map(String::as_str),
            Some("Bearer sk-bob-secret-777")
        );
        assert_eq!(
            last_hdrs.get("x-custom-secret").map(String::as_str),
            Some(secret_hdr_b)
        );
    }

    // Security invariant: credentials.json has 0600 permissions, and secrets never appear in SQLite or GetStatus
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("credentials.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let status_json = serde_json::to_string(&codec::status_from(
        client.get_status(pb::Empty {}).await.unwrap(),
    ))
    .unwrap();
    assert!(!status_json.contains(secret_key_a));
    assert!(!status_json.contains(secret_hdr_b));
    let sqlite_dump = std::fs::read(dir.path().join("state.sqlite3")).unwrap();
    let sqlite_text = String::from_utf8_lossy(&sqlite_dump);
    assert!(!sqlite_text.contains(secret_key_a));
    assert!(!sqlite_text.contains(secret_hdr_b));
    for cfg_file in ["accounts.json", "providers.json"] {
        let cfg_text = std::fs::read_to_string(dir.path().join(cfg_file)).unwrap();
        assert!(!cfg_text.contains(secret_key_a));
        assert!(!cfg_text.contains(secret_hdr_b));
    }

    // DeleteProvider with cascade_accounts=false fails when accounts exist
    let no_cascade = client
        .delete_provider(pb::DeleteProviderRequest {
            id: "multi".into(),
            cascade_accounts: false,
        })
        .await
        .unwrap_err();
    assert_eq!(no_cascade.code, ErrorCode::InvalidRequest);

    // DeleteProvider with cascade_accounts=true cleans up accounts & secrets
    client
        .delete_provider(pb::DeleteProviderRequest {
            id: "multi".into(),
            cascade_accounts: true,
        })
        .await
        .unwrap();
    let secrets = SecretStore::for_home(dir.path());
    assert!(secrets.get_account(&acct_b.id).unwrap().is_none());

    client.close().await.unwrap();
}

#[test]
fn extra_body_protection_and_unsupported_wire_api() {
    let manifest = ProviderManifest {
        id: "bad-wire".into(),
        name: "Bad Wire".into(),
        version: "v1".into(),
        kind: "openai_compat".into(),
        openai_compat: Some(OpenAiCompatConfig {
            base_url: "http://127.0.0.1:9999/v1".into(),
            wire_api: "responses".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = manifest.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::UnsupportedCapability);

    let protected = ProviderManifest {
        id: "bad-extra".into(),
        name: "Bad Extra".into(),
        version: "v1".into(),
        kind: "openai_compat".into(),
        openai_compat: Some(OpenAiCompatConfig {
            base_url: "http://127.0.0.1:9999/v1".into(),
            dialect: Some(OpenAiCompatDialect {
                extra_body_json: Some(r#"{"model":"hijack"}"#.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err2 = protected.validate().unwrap_err();
    assert_eq!(err2.code, ErrorCode::InvalidRequest);
}

#[tokio::test] // default current_thread runtime!
async fn single_thread_tokio_runtime_bridge_does_not_panic() {
    let srv = spawn_mock_server(Arc::new(|_req| {
        sse_response(vec![json!({
            "model": "qwen",
            "choices": [{"index": 0, "delta": {"content": "bridge-ok"}, "finish_reason": "stop"}]
        })])
    }));
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let provider = OpenAiCompatProvider::new(ProviderManifest {
        id: "bridge".into(),
        name: "Bridge".into(),
        version: "v1".into(),
        kind: "openai_compat".into(),
        default_model: Some("qwen".into()),
        openai_compat: Some(OpenAiCompatConfig {
            base_url: srv.base_url.clone(),
            preset: Some("local".into()),
            auth_mode: AuthMode::Optional,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    let account = Account {
        id: "bridge-default".into(),
        provider: "bridge".into(),
        state: "ready".into(),
        identity: None,
        label: None,
        browser: None,
        api_key_env: None,
        user_field: None,
        header_names: Vec::new(),
        credentials_configured: false,
    };
    let mut session = Session {
        id: "s1".into(),
        provider: "bridge".into(),
        account_id: "bridge-default".into(),
        transport: ProviderTransport::Api,
        mode: SessionMode::Chat,
        target_id: None,
        remote_url: None,
        remote_session_id: None,
        history: Vec::new(),
        state: SessionState::Ready,
        model: None,
        thinking: None,
        tool_digest: String::new(),
        remote_turns: 0,
        last_used: now_ms(),
        reuse_scope: None,
    };
    let ctx = ProviderContext::with_store(&store);
    let res = provider
        .generate(
            &ctx,
            &account,
            &mut session,
            &TurnRequest::text("hello"),
            CancelToken::new(),
            &mut |_, _| Ok(()),
        )
        .unwrap();
    assert_eq!(res.text, "bridge-ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_get_usage_fetches_api_quota_on_remote_provider_host_and_merges_workspace_totals() {
    let srv = spawn_mock_server(Arc::new(|req| {
        if req.path == "/user/balance" {
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer sk-remote-deepseek-secret")
            );
            return json_response(
                StatusCode::OK,
                json!({
                    "is_available": true,
                    "balance_infos": [{
                        "currency": "USD",
                        "total_balance": "4.82",
                        "granted_balance": "0.00",
                        "topped_up_balance": "4.82"
                    }]
                }),
            );
        }
        sse_response(vec![json!({
            "model": "deepseek-chat",
            "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 10, "total_tokens": 50}
        })])
    }));

    let provider_dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let provider_host = Host::provider(provider_dir.path()).unwrap();
    let tls_opts = volvoxcode::rpc::server_cmd::Options {
        root: provider_dir.path().into(),
        listen: "127.0.0.1:0".into(),
        self_signed: true,
        names: vec!["127.0.0.1".into()],
        ..Default::default()
    };
    let tls = tls_opts.identity().unwrap();
    let ca_cert = provider_dir.path().join("tls/ca-certificate.pem");
    let pin =
        volvoxcode::rpc::server_cmd::certificate_fingerprint(&std::fs::read(&ca_cert).unwrap())
            .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(volvoxcode::rpc::server::serve(
        provider_host.clone(),
        Some("quota-token".into()),
        tokio_stream::wrappers::TcpListenerStream::new(listener),
        tls,
    ));

    let workspace_host = volvoxcode::rpc::relay::workspace(
        workspace_dir.path(),
        volvoxcode::rpc::client::Connection::Grpc {
            endpoint,
            token: "quota-token".into(),
            ca_file: None,
            server_name: None,
            tls_pin: Some(pin),
        },
    )
    .await
    .unwrap();
    let client =
        RpcClient::embedded(workspace_host.clone(), tokio::runtime::Handle::current()).unwrap();

    // Register provider and store the secret ONLY on the provider host via RPC.
    client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(openai_provider_req(
                "deepseek",
                &srv.base_url,
                Some("deepseek"),
                pb::AuthMode::ApiKey,
                Some("deepseek-chat"),
            )),
            ensure_default_account: true,
            initial_credentials: Some(pb::AccountCredentials {
                api_key: Some("sk-remote-deepseek-secret".into()),
                ..Default::default()
            }),
            set_active: true,
        })
        .await
        .unwrap();

    // Verify the workspace root never received the credentials file.
    assert!(!workspace_dir.path().join("credentials.json").exists());

    let status = client.get_status(pb::Empty {}).await.unwrap();
    assert_eq!(
        status.provider_connection.as_ref().map(|c| c.connected),
        Some(true)
    );
    let acct_id = status.active_account_id.unwrap();

    // Run one turn so workspace usage totals are non-zero.
    let turn_ref = client
        .create_turn(pb::TurnRequest {
            account_id: acct_id.clone(),
            messages: vec![pb::Message {
                role: "user".into(),
                blocks: vec![pb::ContentBlock {
                    value: Some(pb::content_block::Value::Text("hi".into())),
                }],
            }],
            mode: pb::ProviderSessionMode::Chat as i32,
            retention: pb::ProviderSessionRetention::Retain as i32,
            timeout_secs: 30,
            ..Default::default()
        })
        .await
        .unwrap();
    let done = wait_turn_done(&client, &turn_ref.id).await;
    assert_eq!(done.state, "completed");

    // Query unified GetUsage through the workspace host -> remote provider host.
    let usage = client
        .get_account_usage(pb::AccountRef {
            account_id: acct_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(usage.account_id, acct_id);
    assert_eq!(usage.provider_id, "deepseek");
    assert_eq!(usage.server_id, provider_host.server_id);
    let Some(pb::account_usage::Quota::Api(api)) = usage.quota else {
        panic!("expected Api quota variant");
    };
    assert_eq!(api.provider_id, "deepseek");
    assert_eq!(api.lines.len(), 1);
    assert_eq!(api.lines[0].label, "Balance");
    assert!(api.lines[0].value.contains("4.82 USD"));
    assert!(api.note.is_none());
    assert!(usage
        .by_provider
        .iter()
        .any(|s| s.provider == "deepseek" && s.usage.as_ref().is_some_and(|u| u.completed >= 1)));
    assert!(usage.total.as_ref().is_some_and(|t| t.completed >= 1));

    // Also verify presentation JSON projection returns the unified payload.
    let projected = volvoxcode::rpc::workspace_client::presentation(
        &client,
        "GET",
        &format!("/api/accounts/{acct_id}/usage"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(projected["kind"], "api");
    assert_eq!(projected["provider_id"], "deepseek");
    assert!(projected["api"]["lines"][0]["value"]
        .as_str()
        .unwrap()
        .contains("4.82 USD"));

    client.close().await.unwrap();
    workspace_host.shutdown();
    provider_host.shutdown();
    let _ = server_task.await.unwrap();
}

fn live_tests_enabled() -> bool {
    std::env::var("VOLVOX_LIVE_TESTS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn load_deepseek_api_key() -> Option<String> {
    if let Ok(val) = std::env::var("DEEPSEEK_API_KEY") {
        let trimmed = val.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    let env_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".env.local");
    let content = std::fs::read_to_string(env_path).ok()?;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == "DEEPSEEK_API_KEY" {
                let cleaned = value.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() {
                    return Some(cleaned.to_owned());
                }
            }
        }
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_deepseek_relay_native_tools_and_parallel_subagents() {
    if !live_tests_enabled() {
        eprintln!(
            "skipping live_deepseek_relay_native_tools_and_parallel_subagents: set VOLVOX_LIVE_TESTS=1 to run live API tests"
        );
        return;
    }
    let Some(api_key) = load_deepseek_api_key() else {
        eprintln!(
            "skipping live_deepseek_relay_native_tools_and_parallel_subagents: DEEPSEEK_API_KEY not set in env or .env.local"
        );
        return;
    };

    let provider_dir = tempfile::tempdir().unwrap();
    let providers_empty = provider_dir.path().join("providers");
    let workspace_dir = tempfile::tempdir().unwrap();
    let project_dir = tempfile::tempdir().unwrap();
    std::fs::write(project_dir.path().join("alpha.txt"), "ALPHA_LIVE_42\n").unwrap();
    std::fs::write(project_dir.path().join("beta.txt"), "BETA_LIVE_99\n").unwrap();

    let provider_host =
        Host::provider_with_providers_dir(provider_dir.path(), Some(&providers_empty)).unwrap();
    let tls_opts = volvoxcode::rpc::server_cmd::Options {
        root: provider_dir.path().into(),
        listen: "127.0.0.1:0".into(),
        self_signed: true,
        names: vec!["127.0.0.1".into()],
        ..Default::default()
    };
    let tls = tls_opts.identity().unwrap();
    let ca_cert = provider_dir.path().join("tls/ca-certificate.pem");
    let pin =
        volvoxcode::rpc::server_cmd::certificate_fingerprint(&std::fs::read(&ca_cert).unwrap())
            .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(volvoxcode::rpc::server::serve(
        provider_host.clone(),
        Some("live-deepseek-token".into()),
        tokio_stream::wrappers::TcpListenerStream::new(listener),
        tls,
    ));

    let workspace_host = volvoxcode::rpc::relay::workspace(
        workspace_dir.path(),
        volvoxcode::rpc::client::Connection::Grpc {
            endpoint,
            token: "live-deepseek-token".into(),
            ca_file: None,
            server_name: None,
            tls_pin: Some(pin),
        },
    )
    .await
    .unwrap();
    let client =
        RpcClient::embedded(workspace_host.clone(), tokio::runtime::Handle::current()).unwrap();

    client
        .upsert_provider(pb::UpsertProviderRequest {
            provider: Some(pb::ProviderSpec {
                id: "deepseek".into(),
                name: "DeepSeek".into(),
                version: "v1".into(),
                default_model: Some("deepseek-chat".into()),
                capabilities: Some(pb::ProviderCapabilities {
                    native_tools: true,
                    streaming: true,
                    ..Default::default()
                }),
                config: Some(pb::provider_spec::Config::OpenaiCompat(
                    pb::OpenAiCompatConfig {
                        base_url: "https://api.deepseek.com/v1".into(),
                        preset: Some("deepseek".into()),
                        auth_mode: pb::AuthMode::ApiKey as i32,
                        context_window: Some(128_000),
                        ..Default::default()
                    },
                )),
            }),
            ensure_default_account: true,
            initial_credentials: Some(pb::AccountCredentials {
                api_key: Some(api_key),
                ..Default::default()
            }),
            set_active: true,
        })
        .await
        .unwrap();

    let ds_info = workspace_host
        .service
        .provider_info("deepseek")
        .expect("deepseek synced into workspace cache");
    assert_eq!(ds_info.transport, ProviderTransport::Api);
    assert!(ds_info.capabilities.native_tools);

    let ws = workspace_host
        .core
        .create_workspace(
            &volvoxcode::core::auth::CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "live-deepseek-ws".into(),
                root_path: Some(project_dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    let session = workspace_host
        .core
        .create_session(
            &volvoxcode::core::auth::CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("Live DeepSeek Native Tools".into()),
                profile_id: Some("coding".into()),
                model: Some(pb::ModelSelection {
                    account_id: "deepseek".into(),
                    model: Some("deepseek-chat".into()),
                    thinking: None,
                }),
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    let resp = workspace_host
        .core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "live-deepseek-parallel-explore".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text(
                        "Use spawn_agent with mode=\"explore\" in parallel (2 calls in one step): \
                         worker 1 reads alpha.txt and worker 2 reads beta.txt. \
                         Then reply with both exact file contents."
                            .into(),
                    )),
                }],
                busy_policy: pb::BusyPolicy::Reject as i32,
                model_override: None,
            },
            "user_input",
        )
        .unwrap();

    let mut sub = workspace_host
        .core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
            include_ephemeral: false,
            run_id: resp.run_id.clone(),
        })
        .unwrap();

    let completed = tokio::time::timeout(Duration::from_secs(90), async {
        while let Some(Ok(ev)) = sub.recv().await {
            if let Some(pb::session_event::Payload::RunChanged(r)) = ev.payload {
                if r.state == pb::RunState::Completed as i32 {
                    return true;
                }
                if r.state == pb::RunState::Failed as i32 {
                    panic!("live DeepSeek run failed: {:?}", r.error);
                }
            }
        }
        false
    })
    .await
    .expect("live DeepSeek run timed out after 90s");
    assert!(completed);

    // Inspect persisted runs in Provider Host SQLite store (equivalent to ~/.volvoxcode/server/state.sqlite3).
    let runs: Vec<Run> = provider_host.service.store.list("local", "run").unwrap();
    assert!(
        runs.len() >= 2,
        "expected multiple native tool-calling runs (parent + subagents), got {}",
        runs.len()
    );
    let mut saw_native_tool_calls = false;
    let mut saw_system_role = false;
    let mut saw_tool_role = false;
    for run in &runs {
        assert_eq!(
            run.state, "completed",
            "run {} error: {:?}",
            run.id, run.error
        );
        assert!(
            !run.request.tools.is_empty(),
            "run {} dispatched with tools_count=0 (native tools broken!)",
            run.id
        );
        assert_eq!(
            run.request.tool_choice,
            ToolChoice::Auto,
            "run {} must set tool_choice=Auto",
            run.id
        );
        if run.request.messages.iter().any(|m| m.role == Role::System) {
            saw_system_role = true;
        }
        if run.request.messages.iter().any(|m| m.role == Role::Tool) {
            saw_tool_role = true;
        }
        let res = run.result.as_ref().expect("completed run has result");
        if !res.tool_calls.is_empty() {
            saw_native_tool_calls = true;
        }
        assert!(
            !res.text.contains("DSML"),
            "run {} leaked raw DSML markup in text: {}",
            run.id,
            res.text
        );
    }
    assert!(
        saw_native_tool_calls,
        "expected native JSON tool_calls from DeepSeek"
    );
    assert!(
        saw_system_role,
        "expected Role::System messages in DeepSeek requests"
    );
    assert!(
        saw_tool_role,
        "expected structured Role::Tool results in DeepSeek requests"
    );

    // Verify final assistant timeline message includes both real file contents.
    let page = workspace_host
        .core
        .store
        .get_timeline(&pb::GetTimelineRequest {
            session_id: session.id.clone(),
            before_seq: None,
            after_seq: None,
            limit: 50,
        })
        .unwrap();
    let final_reply = page
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.body {
            Some(pb::timeline_item::Body::AssistantMessage(a)) => Some(
                a.parts
                    .iter()
                    .filter_map(|p| match &p.kind {
                        Some(pb::content_part::Kind::Text(t)) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        final_reply.contains("ALPHA_LIVE_42") && final_reply.contains("BETA_LIVE_99"),
        "expected final DeepSeek reply to include both tokens, got: {final_reply}"
    );
    assert!(
        !final_reply.contains("DSML"),
        "final reply must not leak DSML markup: {final_reply}"
    );

    // Verify zero API sessions were leased in Provider Host TabPool.
    for ps in provider_host
        .service
        .store
        .list::<Session>("local", "session")
        .unwrap()
    {
        assert!(
            !provider_host.service.tab_pool.is_session_leased(&ps.id),
            "API session {} must not be leased in TabPool",
            ps.id
        );
    }

    eprintln!(
        "LIVE DEEPSEEK VERIFIED: {} runs completed over Relay with native tools, tool_choice=auto, Role::System + Role::Tool, zero DSML leaks! Reply: {}",
        runs.len(),
        final_reply.replace('\n', " ")
    );

    client.close().await.unwrap();
    workspace_host.shutdown();
    provider_host.shutdown();
    let _ = server_task.await.unwrap();
}
