//! End-to-end contract tests for Volvox v1 Core Architecture.
use futures_util::StreamExt;
use serde_json::json;
use std::sync::Arc;
use volvoxcode::{
    agent::{AgentBackend, AgentStepRequest, AgentStepResponse},
    channels::{
        coalescer::{
            is_actor_allowed, parse_interaction_callback, split_markdown_chunks, ThrottledStatus,
        },
        telegram::{TelegramAdapter, TelegramConfig},
    },
    core::{
        auth::CallerIdentity,
        model::PERSONAL_WORKSPACE_ID,
        orchestrator::{BackendFactory, RunBackendSpec},
        triggers::cron_matches_utc_minute,
        VolvoxCore,
    },
    domain::{ErrorCode, StepTiming, ThoughtBlock, ToolCall, ToolKind},
    rpc::{client::RpcClient, host::Host, pb},
    service::{Service, WebBackend},
    store::Store,
};

struct MockEchoBackend {
    reply: String,
    ask_user_first: bool,
    asked: bool,
    emit_thought: bool,
    gate: Option<volvoxcode::agent::CancelToken>,
}

impl AgentBackend for MockEchoBackend {
    fn supports_native_tools(&mut self) -> bool {
        true
    }
    fn ask_step(
        &mut self,
        prompt: &str,
        _is_first_step: bool,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<String, String> {
        let out = format!("{}: {}", self.reply, prompt);
        on_chunk(&out);
        Ok(out)
    }
    fn ask_structured(
        &mut self,
        req: &AgentStepRequest,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<AgentStepResponse, String> {
        if let Some(gate) = &self.gate {
            let rt = tokio::runtime::Handle::current();
            rt.block_on(gate.cancelled());
        }
        if self.ask_user_first && !self.asked {
            self.asked = true;
            return Ok(AgentStepResponse {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    kind: ToolKind::Function,
                    id: "call_ask_1".into(),
                    name: "ask_user".into(),
                    arguments: json!({
                        "question": "Pick a target environment",
                        "options": [
                            {"id": "staging", "label": "Staging"},
                            {"id": "prod", "label": "Production"}
                        ]
                    }),
                }],
                thoughts: Vec::new(),
                timing: StepTiming::default(),
                usage: None,
                finish_reason: Some("tool_calls".into()),
            });
        }
        let text = if self.asked {
            format!(
                "Confirmed: {}",
                req.fallback_prompt.lines().last().unwrap_or("")
            )
        } else {
            format!("{}: {}", self.reply, req.fallback_prompt)
        };
        on_chunk(&text);
        let thoughts = if self.emit_thought {
            vec![ThoughtBlock::plain("secret reasoning chain")]
        } else {
            Vec::new()
        };
        Ok(AgentStepResponse {
            text,
            tool_calls: Vec::new(),
            thoughts,
            timing: StepTiming::default(),
            usage: None,
            finish_reason: Some("stop".into()),
        })
    }
}

fn mock_factory(reply: &'static str, ask_user_first: bool, emit_thought: bool) -> BackendFactory {
    Arc::new(move |_spec: &RunBackendSpec| {
        Ok(Box::new(MockEchoBackend {
            reply: reply.into(),
            ask_user_first,
            asked: false,
            emit_thought,
            gate: None,
        }))
    })
}

#[tokio::test]
async fn phase1_store_profiles_notes_idempotency_and_atomic_cas() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();

    // 4 built-in profiles + default personal workspace seeded automatically
    let profiles = store.list_profiles().unwrap();
    let ids: Vec<_> = profiles.iter().map(|p| p.id.as_str()).collect();
    assert!(ids.contains(&"coding"));
    assert!(ids.contains(&"notebook"));
    assert!(ids.contains(&"assistant"));
    assert!(ids.contains(&"chat"));

    let personal = store.get_workspace(PERSONAL_WORKSPACE_ID).unwrap();
    assert_eq!(personal.default_profile_id, "assistant");
    assert!(personal.root_path.is_none());

    // Save Markdown note -> mirrored to spaces/<ws_id>/notes/<slug>.md + indexed in FTS5
    let note = store
        .save_note(pb::SaveNoteRequest {
            workspace_id: PERSONAL_WORKSPACE_ID.into(),
            slug: "Architecture Decisions".into(),
            title: "Architecture Decisions".into(),
            content: "Volvox uses orthogonal Workspaces and Sessions.".into(),
            tags: vec!["design".into(), "core".into()],
        })
        .unwrap();
    assert_eq!(note.slug, "architecture-decisions");
    let md_path = store
        .workspace_notes_dir(PERSONAL_WORKSPACE_ID)
        .join("architecture-decisions.md");
    assert!(md_path.exists());
    let md_body = std::fs::read_to_string(&md_path).unwrap();
    assert!(md_body.contains("Volvox uses orthogonal Workspaces and Sessions."));

    let hits = volvoxcode::knowledge::query(
        &store,
        "orthogonal",
        Some(&format!("ws:{PERSONAL_WORKSPACE_ID}:notes")),
        5,
    )
    .unwrap();
    assert!(!hits.is_empty());

    // Atomic Interaction CAS: first responder wins, second gets Conflict
    let ses = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: PERSONAL_WORKSPACE_ID.into(),
                title: Some("CAS test".into()),
                profile_id: None,
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(
            &ses.id,
            "user_input",
            &pb::InputOrigin {
                channel_id: "tui:local".into(),
                actor_id: "owner".into(),
                actor_name: "Owner".into(),
                external_message_id: None,
            },
        )
        .unwrap();
    let ix = store
        .create_interaction(pb::Interaction {
            id: String::new(),
            workspace_id: PERSONAL_WORKSPACE_ID.into(),
            session_id: ses.id.clone(),
            run_id: run.id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 0,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![pb::ProposedToolCall {
                        call_id: "c1".into(),
                        tool_name: "run_shell".into(),
                        args_json: r#"{"command":"cargo test"}"#.into(),
                        summary: "run_shell cargo test".into(),
                        escalation_kind: pb::EscalationKind::ToolExecution as i32,
                        target_resource: None,
                        risk_warning: None,
                    }],
                    source_label: None,
                    parent_call_id: None,
                    subagent_id: None,
                    step: 1,
                    subagent_mode: None,
                    always_allow: None,
                },
            )),
            resolution: None,
        })
        .unwrap();

    let res_ok = store.resolve_interaction_cas(
        &ix.id,
        pb::InteractionResolution {
            resolved_by: Some(pb::InputOrigin {
                channel_id: "telegram:main".into(),
                actor_id: "tg:1".into(),
                actor_name: "Owner".into(),
                external_message_id: None,
            }),
            resolved_at_ms: 100,
            decision: Some(pb::interaction_resolution::Decision::ToolApproval(
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::AllowOnce as i32,
                    ..Default::default()
                },
            )),
        },
    );
    assert!(res_ok.is_ok());

    let res_conflict = store.resolve_interaction_cas(
        &ix.id,
        pb::InteractionResolution {
            resolved_by: Some(pb::InputOrigin {
                channel_id: "tui:local".into(),
                actor_id: "owner".into(),
                actor_name: "Owner".into(),
                external_message_id: None,
            }),
            resolved_at_ms: 101,
            decision: Some(pb::interaction_resolution::Decision::ToolApproval(
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::Deny as i32,
                    ..Default::default()
                },
            )),
        },
    );
    assert_eq!(res_conflict.unwrap_err().code, ErrorCode::Conflict);

    // Crash recovery transitions running runs -> interrupted & pending interactions -> cancelled
    let (interrupted, _) = store.recover_core_state().unwrap();
    assert_eq!(interrupted, 1);
}

#[tokio::test]
async fn phase2_multi_subscriber_sync_ask_user_and_temp_privacy() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let core = VolvoxCore::new(store.clone(), mock_factory("ACK", true, true));

    // Create a `/temp` session in personal workspace (tests /temp privacy + ask_user)
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: PERSONAL_WORKSPACE_ID.into(),
                title: Some("Multi-channel sync".into()),
                profile_id: Some("assistant".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: true,
            },
        )
        .unwrap();

    // Two independent clients (e.g. TUI + App) subscribe to the same session simultaneously
    let mut sub1 = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(0)),
            include_ephemeral: true,
            run_id: None,
        })
        .unwrap();
    let mut sub2 = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(0)),
            include_ephemeral: true,
            run_id: None,
        })
        .unwrap();

    // Send input with idempotency key; duplicate call returns DEDUPLICATED
    let req = pb::SendInputRequest {
        session_id: session.id.clone(),
        idempotency_key: "idem-1".into(),
        origin: Some(pb::InputOrigin {
            channel_id: "telegram:main".into(),
            actor_id: "tg:42".into(),
            actor_name: "Alice".into(),
            external_message_id: Some("99".into()),
        }),
        parts: vec![pb::ContentPart {
            kind: Some(pb::content_part::Kind::Text("Deploy service".into())),
        }],
        busy_policy: pb::BusyPolicy::Steer as i32,
        model_override: None,
    };
    let first = core
        .orchestrator
        .send_input(req.clone(), "user_input")
        .unwrap();
    assert_eq!(first.disposition, pb::InputDisposition::StartedRun as i32);
    let dup = core.orchestrator.send_input(req, "user_input").unwrap();
    assert_eq!(dup.disposition, pb::InputDisposition::Deduplicated as i32);
    assert_eq!(dup.item_id, first.item_id);

    // Wait for InteractionRequested from ask_user on sub1, then resolve it
    let mut ix_id = None;
    let mut saw_sub1_completed = false;
    while let Some(Ok(ev)) = sub1.recv().await {
        match ev.payload {
            Some(pb::session_event::Payload::InteractionRequested(ix)) => {
                ix_id = Some(ix.id.clone());
                let resolved = core
                    .interactions
                    .respond(pb::RespondInteractionRequest {
                        interaction_id: ix.id,
                        actor: Some(pb::InputOrigin {
                            channel_id: "tui:local".into(),
                            actor_id: "owner".into(),
                            actor_name: "Owner".into(),
                            external_message_id: None,
                        }),
                        decision: Some(pb::respond_interaction_request::Decision::UserQuestion(
                            pb::UserQuestionAnswer {
                                selected_option_ids: vec!["staging".into()],
                                free_text: None,
                            },
                        )),
                    })
                    .unwrap();
                assert_eq!(resolved.state, pb::InteractionState::Resolved as i32);
            }
            Some(pb::session_event::Payload::RunChanged(r))
                if r.state == pb::RunState::Completed as i32 =>
            {
                saw_sub1_completed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(ix_id.is_some(), "expected ask_user interaction");
    assert!(saw_sub1_completed, "expected run completion on sub1");

    // Verify sub2 ALSO received the interaction and completion events
    let mut saw_sub2_ix = false;
    let mut saw_sub2_completed = false;
    while let Some(Ok(ev)) = sub2.recv().await {
        match ev.payload {
            Some(pb::session_event::Payload::InteractionRequested(_)) => saw_sub2_ix = true,
            Some(pb::session_event::Payload::RunChanged(r))
                if r.state == pb::RunState::Completed as i32 =>
            {
                saw_sub2_completed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_sub2_ix);
    assert!(saw_sub2_completed);

    // Verify /temp privacy policy: ThoughtItem has TempStatsOnly & empty raw blocks!
    let page = store
        .get_timeline(&pb::GetTimelineRequest {
            session_id: session.id.clone(),
            before_seq: None,
            after_seq: None,
            limit: 50,
        })
        .unwrap();
    let thought_item = page
        .items
        .iter()
        .find_map(|i| match &i.body {
            Some(pb::timeline_item::Body::Thought(t)) => Some(t),
            _ => None,
        })
        .expect("thought item should be recorded");
    let st = thought_item.thought.as_ref().unwrap();
    assert_eq!(st.status, pb::ThoughtStatus::TempStatsOnly as i32);
    assert!(
        st.blocks.is_empty(),
        "ephemeral session must strip raw thought blocks"
    );
}

#[tokio::test]
async fn phase2_principal_auth_blocks_remote_root_path_and_revoked_tokens() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let core = VolvoxCore::new(store.clone(), mock_factory("OK", false, false));

    let created = store
        .create_principal(pb::CreatePrincipalRequest {
            kind: pb::PrincipalKind::PairedDevice as i32,
            label: "iPhone".into(),
            scopes: Some(pb::PrincipalScopes {
                workspace_ids: vec![PERSONAL_WORKSPACE_ID.into()],
                allow_all_workspaces: false,
                allow_approvals: true,
                allow_admin: false,
            }),
        })
        .unwrap();
    let principal = created.principal.unwrap();
    let verified = store
        .verify_principal_token(&created.bearer_token)
        .unwrap()
        .expect("valid token");
    assert_eq!(verified.id, principal.id);

    // Remote principal cannot inject local root_path
    let caller = CallerIdentity::Principal(verified);
    let err = core
        .create_workspace(
            &caller,
            pb::CreateWorkspaceRequest {
                name: "Escape".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some("/etc".into()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);

    // Revoked token is rejected
    store.revoke_principal(&principal.id).unwrap();
    assert!(store
        .verify_principal_token(&created.bearer_token)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn phase4_and_5_coalescer_cron_webhook_and_telegram_e2e() {
    // 1. Coalescer: markdown fence preservation & default-deny
    let long_code = format!("```rust\n{}\n```", "let x = 1;\n".repeat(40));
    let chunks = split_markdown_chunks(&long_code, 120);
    assert!(chunks.len() > 1);
    for c in &chunks {
        assert!(
            c.contains("```"),
            "each chunk must keep balanced code fences"
        );
    }

    let mut throttle = ThrottledStatus::new(std::time::Duration::from_secs(60));
    assert!(throttle.should_emit("step 1").is_some());
    assert!(throttle.should_emit("step 2").is_none());

    let binding = pb::ChannelBinding {
        allowed_actor_ids: vec![],
        ..Default::default()
    };
    assert!(!is_actor_allowed(&binding, "tg:123"));

    let cb_req = parse_interaction_callback(
        "ix:ix_42:allow_once",
        pb::InputOrigin {
            channel_id: "telegram:main".into(),
            actor_id: "tg:1".into(),
            actor_name: "Owner".into(),
            external_message_id: None,
        },
    )
    .unwrap();
    assert_eq!(cb_req.interaction_id, "ix_42");

    // 2. Cron expression matcher (2026-12-02 09:00:00 UTC is Wednesday = dow 3)
    // 2026-12-02T09:00:00Z = 1796202000
    assert!(cron_matches_utc_minute("0 9 * * 1-5", 1796202000));
    assert!(!cron_matches_utc_minute("30 9 * * 1-5", 1796202000));

    // 3. Webhook trigger firing
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let core = VolvoxCore::new(store.clone(), mock_factory("HOOK_OK", false, false));
    let trg = store
        .upsert_trigger(pb::UpsertTriggerRequest {
            id: None,
            workspace_id: PERSONAL_WORKSPACE_ID.into(),
            target_session_id: None,
            name: "GitHub Push".into(),
            enabled: true,
            prompt_template: "Review commit: {{payload}}".into(),
            schedule: Some(pb::upsert_trigger_request::Schedule::WebhookSlug(
                "gh-push".into(),
            )),
            webhook_secret_ref: None,
            notify_binding_ids: vec![],
        })
        .unwrap();
    assert!(!trg.id.is_empty());
    let fired = core.triggers.fire_webhook("gh-push", "abc123").unwrap();
    assert_eq!(fired.disposition, pb::InputDisposition::StartedRun as i32);

    // 4. Embedded FFI RPC roundtrip + TelegramAdapter mock API E2E
    let tmp2 = tempfile::tempdir().unwrap();
    let store2 = Store::open(tmp2.path()).unwrap();
    let service = Service::new(store2.clone(), Arc::new(WebBackend::new(store2))).unwrap();
    let host = Host::workspace_with_service(service, None, None, None).unwrap();
    let rpc = RpcClient::embedded(host, tokio::runtime::Handle::current()).unwrap();

    // Verify FFI RPC can list workspaces & create session
    let ws_list = rpc
        .workspace()
        .list_workspaces(pb::ListWorkspacesRequest {
            include_archived: false,
        })
        .await
        .unwrap();
    assert!(!ws_list.workspaces.is_empty());

    // Start a mock Telegram HTTP server
    let received_messages = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let recv_clone = Arc::clone(&received_messages);
    let app = axum::Router::new().route(
        "/botTEST_TOKEN/sendMessage",
        axum::routing::post(move |axum::Json(payload): axum::Json<serde_json::Value>| {
            let recv = Arc::clone(&recv_clone);
            async move {
                recv.lock().await.push(payload);
                axum::Json(json!({"ok": true, "result": {"message_id": 1}}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let adapter = TelegramAdapter::new(
        TelegramConfig {
            bot_token: "TEST_TOKEN".into(),
            api_base: format!("http://{addr}"),
            channel_id: "telegram:test".into(),
            default_workspace_id: PERSONAL_WORKSPACE_ID.into(),
            allowed_actor_ids: vec!["tg:777".into()],
            allow_approvals: true,
        },
        rpc.clone(),
    );
    rpc.channel()
        .register_channel(pb::RegisterChannelRequest {
            id: "telegram:test".into(),
            kind: pb::ChannelKind::Telegram as i32,
            display_name: "Test Bot".into(),
            capabilities: None,
        })
        .await
        .unwrap();

    // Unauthorized actor is ignored
    let cancel = volvoxcode::agent::CancelToken::new();
    adapter
        .handle_update(
            &json!({
                "update_id": 1,
                "message": {
                    "message_id": 10,
                    "chat": {"id": 555},
                    "from": {"id": 999, "first_name": "Mallory"},
                    "text": "/new"
                }
            }),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(received_messages.lock().await.is_empty());

    // Authorized actor runs /new -> creates session & sends confirmation to mock Telegram API!
    adapter
        .handle_update(
            &json!({
                "update_id": 2,
                "message": {
                    "message_id": 11,
                    "chat": {"id": 555},
                    "from": {"id": 777, "first_name": "Owner"},
                    "text": "/new"
                }
            }),
            cancel.clone(),
        )
        .await
        .unwrap();
    let sent = received_messages.lock().await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0]["text"]
        .as_str()
        .unwrap()
        .contains("Started new session: ses_"));

    // Verify SubscribeGlobal over FFI receives session_changed events
    let mut global_stream = rpc
        .subscribe_global(pb::SubscribeGlobalRequest {
            after_global_seq: None,
            workspace_ids: vec![],
        })
        .await
        .unwrap();
    let created_ses = rpc
        .session()
        .create_session(pb::CreateSessionRequest {
            workspace_id: PERSONAL_WORKSPACE_ID.into(),
            title: Some("Global Bus Check".into()),
            profile_id: None,
            model: None,
            isolation: pb::SessionIsolation::SharedDir as i32,
            policy_override: None,
            temporary: false,
        })
        .await
        .unwrap();
    let ev = tokio::time::timeout(std::time::Duration::from_secs(3), global_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match ev.payload {
        Some(pb::global_event::Payload::SessionChanged(s)) => {
            assert_eq!(s.id, created_ses.id);
        }
        other => panic!("expected SessionChanged, got {other:?}"),
    }

    cancel.cancel();
    server_task.abort();
    let _ = rpc.close().await;
}

#[tokio::test]
async fn phase6_proto_hardening_and_multi_provider_delegate() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();

    // 1. Per-(binding_id, session_id) delivery cursors + HeartbeatChannel + UnregisterChannel
    let ch = store
        .register_channel(pb::RegisterChannelRequest {
            id: "slack:ops".into(),
            kind: pb::ChannelKind::Slack as i32,
            display_name: "Ops Slack".into(),
            capabilities: None,
        })
        .unwrap();
    assert!(ch.online);
    let hb = store.heartbeat_channel("slack:ops").unwrap();
    assert!(hb.last_seen_ms >= ch.last_seen_ms);

    let bnd = store
        .upsert_binding(pb::UpsertBindingRequest {
            id: None,
            channel_id: "slack:ops".into(),
            external_chat_id: "C123".into(),
            external_thread_id: None,
            routing_policy: pb::RoutingPolicy::SwitchableInbox as i32,
            workspace_id: PERSONAL_WORKSPACE_ID.into(),
            session_id: None,
            allowed_actor_ids: vec!["U1".into()],
            allow_approvals: true,
        })
        .unwrap();
    store.ack_delivery(&bnd.id, "ses_a", 12).unwrap();
    store.ack_delivery(&bnd.id, "ses_b", 5).unwrap();
    assert_eq!(store.get_delivery_cursor(&bnd.id, "ses_a").unwrap(), 12);
    assert_eq!(store.get_delivery_cursor(&bnd.id, "ses_b").unwrap(), 5);
    // Verify read model (ListBindings) returns per-session delivery cursors
    let bindings = store
        .list_bindings(&pb::ListBindingsRequest {
            channel_id: Some("slack:ops".into()),
            workspace_id: None,
            session_id: None,
        })
        .unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].session_delivered_seqs.get("ses_a"), Some(&12));
    assert_eq!(bindings[0].session_delivered_seqs.get("ses_b"), Some(&5));
    store.unregister_channel("slack:ops").unwrap();
    assert!(store.heartbeat_channel("slack:ops").is_err());

    // 2. Explicit clear_default_model & clear_tool_policy_override on UpdateWorkspace
    let ws = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "Multi-Provider Lab".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            description: String::new(),
            root_path: None,
            default_profile_id: "coding".into(),
            default_model: Some(pb::ModelSelection {
                account_id: "claude".into(),
                model: Some("sonnet".into()),
                thinking: None,
            }),
            policy_override: Some({
                let mut p = volvoxcode::agent::sandbox::ExecutionPolicy::read_only();
                p.capabilities.enabled_packs = vec!["fs_read".into()];
                p.approval.auto_approve_packs = vec!["fs_read".into()];
                p.to_proto()
            }),
            instructions: String::new(),
        })
        .unwrap();
    assert!(ws.default_model.is_some());
    let cleared = store
        .update_workspace(pb::UpdateWorkspaceRequest {
            id: ws.id.clone(),
            clear_default_model: true,
            clear_policy_override: true,
            ..Default::default()
        })
        .unwrap();
    assert!(cleared.default_model.is_none());
    assert!(cleared.policy_override.is_none());

    // 3. Multi-provider spawn_agent delegation: master invokes 2 distinct providers in 1 run!
    let invoked_accounts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let invoked_clone = Arc::clone(&invoked_accounts);

    struct ProviderEchoBackend {
        account_id: String,
        step: usize,
    }
    impl AgentBackend for ProviderEchoBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            on_chunk: &mut dyn FnMut(&str),
        ) -> std::result::Result<String, String> {
            let reply = format!("reply_from_{}", self.account_id);
            on_chunk(&reply);
            Ok(reply)
        }
        fn ask_structured(
            &mut self,
            _req: &AgentStepRequest,
            on_chunk: &mut dyn FnMut(&str),
        ) -> std::result::Result<AgentStepResponse, String> {
            self.step += 1;
            if self.account_id == "master" && self.step == 1 {
                return Ok(AgentStepResponse {
                    text: String::new(),
                    tool_calls: vec![
                        ToolCall {
                            kind: ToolKind::Function,
                            id: "call_alpha".into(),
                            name: "spawn_agent".into(),
                            arguments: json!({
                                "mode": "explore",
                                "label": "Alpha",
                                "task": "Research A"
                            }),
                        },
                        ToolCall {
                            kind: ToolKind::Function,
                            id: "call_beta".into(),
                            name: "spawn_agent".into(),
                            arguments: json!({
                                "mode": "review",
                                "label": "Beta",
                                "task": "Research B"
                            }),
                        },
                    ],
                    thoughts: Vec::new(),
                    timing: StepTiming::default(),
                    usage: None,
                    finish_reason: Some("tool_calls".into()),
                });
            }
            let reply = format!("reply_from_{}", self.account_id);
            on_chunk(&reply);
            Ok(AgentStepResponse {
                text: reply,
                tool_calls: Vec::new(),
                thoughts: Vec::new(),
                timing: StepTiming::default(),
                usage: None,
                finish_reason: Some("stop".into()),
            })
        }
    }

    let factory: BackendFactory = Arc::new(move |spec: &RunBackendSpec| {
        let acct = spec
            .model_selection
            .as_ref()
            .map(|m| m.account_id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "master".into());
        invoked_clone.lock().unwrap().push(acct.clone());
        Ok(Box::new(ProviderEchoBackend {
            account_id: acct,
            step: 0,
        }))
    });

    // Configure user-owned per-mode multi-provider routing in settings.json.
    let mut cfg = volvoxcode::store::SubagentConfig::default();
    cfg.set_mode_route(
        volvoxcode::tools::SubagentMode::Explore,
        Some("provider_alpha".into()),
        Some("alpha-1".into()),
        None,
    );
    cfg.set_mode_route(
        volvoxcode::tools::SubagentMode::Review,
        Some("provider_beta".into()),
        Some("beta-2".into()),
        None,
    );
    store.set_subagent_config(&cfg).unwrap();

    let core = VolvoxCore::new(store.clone(), factory);
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("Multi-Provider Delegation".into()),
                profile_id: Some("coding".into()),
                model: Some(pb::ModelSelection {
                    account_id: "master".into(),
                    model: None,
                    thinking: None,
                }),
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: Some({
                    let mut p = volvoxcode::agent::sandbox::ExecutionPolicy::default_coding();
                    p.capabilities.enabled_packs = vec!["delegate".into(), "fs_read".into()];
                    p.approval.auto_approve_packs = vec!["delegate".into(), "fs_read".into()];
                    p.to_proto()
                }),
                temporary: false,
            },
        )
        .unwrap();

    core.orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "multi-prov-1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text(
                        "Compare both providers".into(),
                    )),
                }],
                busy_policy: pb::BusyPolicy::Reject as i32,
                model_override: None,
            },
            "user_input",
        )
        .unwrap();

    // Wait for session to return to IDLE
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let s = store.get_session(&session.id).unwrap();
            if s.status == pb::SessionStatus::Idle as i32 && s.last_seq >= 4 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let called = invoked_accounts.lock().unwrap().clone();
    assert!(called.contains(&"master".to_string()), "called={called:?}");
    assert!(
        called.contains(&"provider_alpha".to_string()),
        "called={called:?}"
    );
    assert!(
        called.contains(&"provider_beta".to_string()),
        "called={called:?}"
    );
}

#[tokio::test]
async fn phase7_rbac_hardening_runtime_thoughts_knowledge_and_bindings() {
    use prost::Message;
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let svc = Service::new(store.clone(), Arc::new(WebBackend::new(store.clone()))).unwrap();
    let host = Host::workspace_with_service(svc, None, None, None).unwrap();

    let ws_a = host
        .core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "WS-A".into(),
                kind: pb::WorkspaceKind::Notebook as i32,
                description: String::new(),
                root_path: None,
                default_profile_id: "notebook".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let ws_b = host
        .core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "WS-B".into(),
                kind: pb::WorkspaceKind::Notebook as i32,
                description: String::new(),
                root_path: None,
                default_profile_id: "notebook".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();

    // Seed notes & thoughts & channel binding in WS-B
    store
        .save_note(pb::SaveNoteRequest {
            workspace_id: ws_b.id.clone(),
            slug: "secret-b".into(),
            title: "Secret B".into(),
            content: "classified_token_alpha_999".into(),
            tags: vec![],
        })
        .unwrap();
    let ses_b = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: ws_b.id.clone(),
                title: Some("B".into()),
                profile_id: Some("notebook".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
            None,
            None,
        )
        .unwrap();
    let step_rec = volvoxcode::agent::AgentStepRecord {
        step: 1,
        model_response: "ok".into(),
        tool_calls: vec![],
        observations: vec![],
        notes: vec![],
        thought: volvoxcode::domain::StepThought::from_blocks_and_tokens(
            vec![ThoughtBlock::Plain {
                text: "Secret workspace B thought".into(),
                signature: None,
            }],
            Some(42),
        ),
        timing: StepTiming::default(),
        usage: None,
        finish_reason: None,
    };
    store
        .record_run_thoughts(
            &volvoxcode::store::thoughts::RunThoughtContext {
                workspace_id: &ws_b.id,
                session_id: &ses_b.id,
                run_id: "run_b_1",
                provider: "anthropic",
                account_id: "acct_1",
                model: "claude",
                thinking_level: "high",
                chat_only: false,
                temp_chat: false,
                task: "secret task",
                created_at_ms: volvoxcode::domain::now_ms(),
            },
            &[step_rec],
        )
        .unwrap();
    let (b_thoughts, _) = store
        .list_thoughts(&volvoxcode::domain::ListThoughtsFilter {
            workspace: Some(ws_b.id.clone()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(b_thoughts.len(), 1);
    let b_thought_id = b_thoughts[0].id.clone();

    store
        .register_channel(pb::RegisterChannelRequest {
            id: "tg:test".into(),
            kind: pb::ChannelKind::Telegram as i32,
            display_name: "TG".into(),
            capabilities: None,
        })
        .unwrap();
    let binding_b = store
        .upsert_binding(pb::UpsertBindingRequest {
            id: None,
            channel_id: "tg:test".into(),
            external_chat_id: "chat-b".into(),
            external_thread_id: None,
            workspace_id: ws_b.id.clone(),
            routing_policy: pb::RoutingPolicy::FixedSession as i32,
            session_id: Some(ses_b.id.clone()),
            allowed_actor_ids: vec!["user1".into()],
            allow_approvals: true,
        })
        .unwrap();

    // Create a non-admin principal scoped strictly to WS-A
    let created = store
        .create_principal(pb::CreatePrincipalRequest {
            kind: pb::PrincipalKind::PairedDevice as i32,
            label: "Scoped Phone".into(),
            scopes: Some(pb::PrincipalScopes {
                workspace_ids: vec![ws_a.id.clone()],
                allow_all_workspaces: false,
                allow_approvals: false,
                allow_admin: false,
            }),
        })
        .unwrap();
    let scoped = CallerIdentity::Principal(created.principal.unwrap());

    // 1. Privileged runtime RPCs denied
    assert_eq!(
        host.dispatch_as(&scoped, "/volvox.v1.PlatformService/Shutdown", Vec::new())
            .await
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        host.dispatch_as(
            &scoped,
            "/volvox.v1.AccountService/DeleteAccount",
            pb::AccountRef {
                account_id: "gemini".into(),
            }
            .encode_to_vec(),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );

    // 2. Read-only PlatformService/GetInfo is allowed
    assert!(host
        .dispatch_as(&scoped, "/volvox.v1.PlatformService/GetInfo", Vec::new())
        .await
        .is_ok());

    // 3. Cross-workspace Knowledge, Thought, Workspace, and Channel RPCs denied
    assert_eq!(
        host.dispatch_as(
            &scoped,
            "/volvox.v1.WorkspaceService/QueryKnowledge",
            pb::KnowledgeQuery {
                query: "classified_token_alpha_999".into(),
                workspace_id: None,
                source: Some(format!("ws:{}:notes", ws_b.id)),
                limit: 5,
            }
            .encode_to_vec(),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        host.dispatch_as(
            &scoped,
            "/volvox.v1.WorkspaceService/QueryKnowledge",
            pb::KnowledgeQuery {
                query: "classified".into(),
                workspace_id: None,
                source: Some("global-docs".into()),
                limit: 5,
            }
            .encode_to_vec(),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        host.dispatch_as(
            &scoped,
            "/volvox.v1.WorkspaceService/GetThought",
            pb::ThoughtRef { id: b_thought_id }.encode_to_vec(),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
    let thoughts_raw = host
        .dispatch_as(
            &scoped,
            "/volvox.v1.WorkspaceService/ListThoughts",
            pb::ListThoughtsRequest {
                limit: 20,
                ..Default::default()
            }
            .encode_to_vec(),
        )
        .await
        .unwrap();
    let thoughts_list = pb::ThoughtList::decode(thoughts_raw.as_slice()).unwrap();
    assert!(
        thoughts_list.items.is_empty(),
        "scoped caller must not see WS-B thoughts"
    );

    assert_eq!(
        host.dispatch_as(
            &scoped,
            "/volvox.v1.ChannelService/DeleteBinding",
            pb::BindingRef { id: binding_b.id }.encode_to_vec(),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        host.dispatch_as(
            &scoped,
            "/volvox.v1.WorkspaceService/CreateWorkspace",
            pb::CreateWorkspaceRequest {
                name: "Unauthorized".into(),
                kind: pb::WorkspaceKind::Notebook as i32,
                description: String::new(),
                root_path: None,
                default_profile_id: "notebook".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            }
            .encode_to_vec(),
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::PermissionDenied
    );
}

#[tokio::test]
async fn phase7_multi_turn_history_instructions_and_thoughts_indexing() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();

    let captured_msgs = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let captured_sys = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let msgs_c = Arc::clone(&captured_msgs);
    let sys_c = Arc::clone(&captured_sys);

    struct CaptureBackend {
        msgs: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        sys: Arc<std::sync::Mutex<Vec<String>>>,
        turn_label: String,
    }
    impl AgentBackend for CaptureBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _p: &str,
            _first: bool,
            on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            on_chunk("fallback");
            Ok("fallback".into())
        }
        fn ask_structured(
            &mut self,
            req: &AgentStepRequest,
            on_chunk: &mut dyn FnMut(&str),
        ) -> Result<AgentStepResponse, String> {
            let sys_text: String = req
                .messages
                .iter()
                .filter(|m| m.role == volvoxcode::domain::Role::System)
                .flat_map(|m| m.blocks.iter())
                .filter_map(|b| match b {
                    volvoxcode::domain::Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.sys.lock().unwrap().push(sys_text);
            let texts: Vec<String> = req
                .messages
                .iter()
                .map(|m| {
                    let body: String = m
                        .blocks
                        .iter()
                        .filter_map(|b| match b {
                            volvoxcode::domain::Block::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!("{:?}:{}", m.role, body)
                })
                .collect();
            self.msgs.lock().unwrap().push(texts);
            let reply = format!("ANSWER_{}", self.turn_label);
            on_chunk(&reply);
            Ok(AgentStepResponse {
                text: reply,
                tool_calls: vec![],
                thoughts: vec![ThoughtBlock::Plain {
                    text: format!("THINKING_{}", self.turn_label),
                    signature: None,
                }],
                timing: StepTiming {
                    thinking_ms: 50,
                    answer_ms: 20,
                    tools_ms: 0,
                },
                usage: None,
                finish_reason: Some("stop".into()),
            })
        }
    }

    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter_c = Arc::clone(&counter);
    let factory: BackendFactory = Arc::new(move |_spec| {
        let n = counter_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(Box::new(CaptureBackend {
            msgs: Arc::clone(&msgs_c),
            sys: Arc::clone(&sys_c),
            turn_label: format!("T{n}"),
        }))
    });

    let core = VolvoxCore::new(store.clone(), factory);
    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "InstrWS".into(),
                kind: pb::WorkspaceKind::Notebook as i32,
                description: String::new(),
                root_path: None,
                default_profile_id: "notebook".into(),
                default_model: None,
                policy_override: None,
                instructions: "CUSTOM_WORKSPACE_RULE_XYZ".into(),
            },
        )
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("Multi-Turn".into()),
                profile_id: Some("notebook".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    for (key, prompt) in [
        ("mt-1", "Remember codename ORION"),
        ("mt-2", "What is the codename?"),
    ] {
        let mut sub = core
            .session_bus
            .subscribe(pb::SubscribeSessionRequest {
                session_id: session.id.clone(),
                start_from: Some(pb::subscribe_session_request::StartFrom::LiveOnly(true)),
                include_ephemeral: false,
                run_id: None,
            })
            .unwrap();
        core.orchestrator
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: key.into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text(prompt.into())),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(ev)) = sub.recv().await {
                if let Some(pb::session_event::Payload::RunChanged(r)) = ev.payload {
                    if r.state == pb::RunState::Completed as i32 {
                        break;
                    }
                    if r.state == pb::RunState::Failed as i32
                        || r.state == pb::RunState::Cancelled as i32
                    {
                        panic!(
                            "run ended unexpectedly: state={} err={:?}",
                            r.state, r.error
                        );
                    }
                }
            }
        })
        .await
        .unwrap();
    }

    let sys_prompts = captured_sys.lock().unwrap().clone();
    assert_eq!(sys_prompts.len(), 2);
    assert!(
        sys_prompts[0].contains("CUSTOM_WORKSPACE_RULE_XYZ"),
        "workspace instructions missing from system prompt"
    );
    let msg_batches = captured_msgs.lock().unwrap().clone();
    assert_eq!(msg_batches.len(), 2);
    let turn2_joined = msg_batches[1].join("\n");
    assert!(
        turn2_joined.contains("ORION") && turn2_joined.contains("ANSWER_T1"),
        "turn 2 must receive prior user & assistant history: {turn2_joined}"
    );

    // Verify thoughts were indexed into `thoughts` table by orchestrator
    let (thoughts, total) = store
        .list_thoughts(&volvoxcode::domain::ListThoughtsFilter {
            workspace: Some(ws.id.clone()),
            query: Some("THINKING_T2".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(thoughts[0].conversation_id, session.id);
}

#[tokio::test]
async fn phase7_per_call_partial_approval_and_policy_persistence() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("project");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let store = Store::open(&tmp.path().join("home")).unwrap();

    struct DualWriteBackend {
        step: usize,
    }
    impl AgentBackend for DualWriteBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _p: &str,
            _first: bool,
            on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            on_chunk("done");
            Ok("done".into())
        }
        fn ask_structured(
            &mut self,
            _req: &AgentStepRequest,
            on_chunk: &mut dyn FnMut(&str),
        ) -> Result<AgentStepResponse, String> {
            self.step += 1;
            if self.step == 1 {
                return Ok(AgentStepResponse {
                    text: String::new(),
                    tool_calls: vec![
                        ToolCall {
                            kind: ToolKind::Function,
                            id: "call_allow".into(),
                            name: "write_file".into(),
                            arguments: json!({"path": "allowed.txt", "content": "YES"}),
                        },
                        ToolCall {
                            kind: ToolKind::Function,
                            id: "call_deny".into(),
                            name: "write_file".into(),
                            arguments: json!({"path": "denied.txt", "content": "NO"}),
                        },
                    ],
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    usage: None,
                    finish_reason: Some("tool_calls".into()),
                });
            }
            on_chunk("finished");
            Ok(AgentStepResponse {
                text: "finished".into(),
                tool_calls: vec![],
                thoughts: vec![],
                timing: StepTiming::default(),
                usage: None,
                finish_reason: Some("stop".into()),
            })
        }
    }

    let factory: BackendFactory = Arc::new(|_| Ok(Box::new(DualWriteBackend { step: 0 })));
    let core = VolvoxCore::new(store.clone(), factory);
    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "PartialApproval".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(repo_dir.to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("Partial".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: Some({
                    let mut p = volvoxcode::agent::sandbox::ExecutionPolicy::strict();
                    p.capabilities.enabled_packs = vec!["fs_read".into(), "fs_edit".into()];
                    p.approval.auto_approve_packs = vec!["fs_read".into()];
                    p.to_proto()
                }),
                temporary: false,
            },
        )
        .unwrap();

    let mut sub = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(0)),
            include_ephemeral: true,
            run_id: None,
        })
        .unwrap();

    core.orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "partial-1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("write both".into())),
                }],
                busy_policy: pb::BusyPolicy::Reject as i32,
                model_override: None,
            },
            "user_input",
        )
        .unwrap();

    let mut resolved_ix = false;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(Ok(ev)) = sub.recv().await {
            match ev.payload {
                Some(pb::session_event::Payload::InteractionRequested(ix)) => {
                    let mut per_call = std::collections::HashMap::new();
                    per_call.insert(
                        "call_allow".to_string(),
                        pb::ApprovalAction::AllowSession as i32,
                    );
                    per_call.insert("call_deny".to_string(), pb::ApprovalAction::Deny as i32);
                    core.respond_interaction(
                        &CallerIdentity::LocalOwner,
                        pb::RespondInteractionRequest {
                            interaction_id: ix.id,
                            actor: None,
                            decision: Some(
                                pb::respond_interaction_request::Decision::ToolApproval(
                                    pb::ToolApprovalDecision {
                                        action: pb::ApprovalAction::Deny as i32,
                                        per_call_actions: per_call,
                                        ..Default::default()
                                    },
                                ),
                            ),
                        },
                    )
                    .unwrap();
                    resolved_ix = true;
                }
                Some(pb::session_event::Payload::RunChanged(r))
                    if r.state == pb::RunState::Completed as i32 =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    assert!(resolved_ix, "expected ToolApproval interaction");
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("allowed.txt")).unwrap(),
        "YES"
    );
    assert!(
        !repo_dir.join("denied.txt").exists(),
        "denied tool call must not execute"
    );
    let updated_ses = store.get_session(&session.id).unwrap();
    let policy = updated_ses.policy_override.unwrap();
    let auto_packs = policy
        .approval
        .as_ref()
        .map(|a| a.auto_approve_packs.as_slice())
        .unwrap_or(&[]);
    assert!(
        auto_packs.iter().any(|p| p == "fs_edit"),
        "AllowSession must persist fs_edit into session auto_approve_packs: {:?}",
        auto_packs
    );
}

#[tokio::test]
async fn phase7_worktree_untracked_diff_squash_recovery_fork_and_triggers() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Tester"]);
    std::fs::write(repo_dir.join("shared.txt"), "base line\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);

    let store = Store::open(&tmp.path().join("home")).unwrap();
    let core = VolvoxCore::new(store.clone(), mock_factory("OK", false, false));
    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "GitRepo".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(repo_dir.to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();

    // 1. Worktree session + untracked file diff
    let wt_ses = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("WT".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::GitWorktree as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();
    let wt_path = std::path::PathBuf::from(wt_ses.worktree_path.as_ref().unwrap());
    std::fs::write(wt_path.join("brand_new.txt"), "hello untracked\n").unwrap();
    let diff = core
        .get_session_diff(
            &CallerIdentity::LocalOwner,
            pb::GetSessionDiffRequest {
                session_id: wt_ses.id.clone(),
                stat_only: false,
                max_bytes: 0,
            },
        )
        .unwrap();
    assert!(
        diff.files_changed.iter().any(|f| f == "brand_new.txt"),
        "files_changed={:?}",
        diff.files_changed
    );
    assert!(
        diff.diff.contains("hello untracked"),
        "untracked file content must appear in diff: {}",
        diff.diff
    );

    // 2. ForkSession with GitWorktree creates a real separate worktree
    let forked = core
        .fork_session(
            &CallerIdentity::LocalOwner,
            pb::ForkSessionRequest {
                source_session_id: wt_ses.id.clone(),
                up_to_seq: None,
                title: Some("Forked WT".into()),
                isolation: pb::SessionIsolation::GitWorktree as i32,
                temporary: None,
            },
        )
        .unwrap();
    assert!(forked.worktree_path.is_some());
    assert_ne!(forked.worktree_path, wt_ses.worktree_path);

    // 3. Squash merge conflict recovery keeps main repo clean
    std::fs::write(wt_path.join("shared.txt"), "worktree change\n").unwrap();
    std::fs::write(repo_dir.join("shared.txt"), "main conflicting change\n").unwrap();
    git(&["add", "shared.txt"]);
    git(&["commit", "-m", "main edit"]);
    let merge_res = core
        .merge_worktree(
            &CallerIdentity::LocalOwner,
            pb::MergeWorktreeRequest {
                session_id: wt_ses.id.clone(),
                strategy: pb::MergeStrategy::Squash as i32,
                commit_message: Some("squash".into()),
                delete_after_merge: false,
            },
        )
        .unwrap();
    assert!(!merge_res.merged, "expected squash conflict");
    assert!(
        merge_res.conflict_files.iter().any(|f| f == "shared.txt"),
        "conflict_files={:?}",
        merge_res.conflict_files
    );
    let main_status = volvoxcode::core::worktree::worktree_changed_files(&repo_dir).unwrap();
    assert!(
        main_status.is_empty(),
        "main repo must stay clean after failed squash merge: {main_status:?}"
    );

    // 4. Triggers: FileWatchGlob rejected, cron next_fire_at_ms populated, rapid manual fires distinct
    let fw_err = store
        .upsert_trigger(pb::UpsertTriggerRequest {
            id: None,
            workspace_id: ws.id.clone(),
            target_session_id: None,
            name: "Unsupported".into(),
            enabled: true,
            prompt_template: "hi".into(),
            schedule: Some(pb::upsert_trigger_request::Schedule::FileWatchGlob(
                "**/*.rs".into(),
            )),
            webhook_secret_ref: None,
            notify_binding_ids: vec![],
        })
        .unwrap_err();
    assert_eq!(fw_err.code, ErrorCode::UnsupportedCapability);

    let cron_trg = store
        .upsert_trigger(pb::UpsertTriggerRequest {
            id: None,
            workspace_id: ws.id.clone(),
            target_session_id: None,
            name: "EveryMin".into(),
            enabled: true,
            prompt_template: "ping".into(),
            schedule: Some(pb::upsert_trigger_request::Schedule::CronExpr(
                "* * * * *".into(),
            )),
            webhook_secret_ref: None,
            notify_binding_ids: vec![],
        })
        .unwrap();
    assert!(
        cron_trg.next_fire_at_ms.is_some(),
        "cron trigger should populate next_fire_at_ms"
    );

    let fire1 = core.triggers.fire_now(&cron_trg.id).unwrap();
    let fire2 = core.triggers.fire_now(&cron_trg.id).unwrap();
    assert_ne!(fire1.disposition, pb::InputDisposition::Deduplicated as i32);
    assert_ne!(fire2.disposition, pb::InputDisposition::Deduplicated as i32);
}

#[tokio::test]
async fn stage_update_forwards_thinking_and_turn2_cursor_prevents_turn1_replay() {
    use std::time::Duration;
    use volvoxcode::agent::AgentEvent;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();

    struct StageEchoBackend {
        events: volvoxcode::agent::EventSink,
        turn_counter: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl AgentBackend for StageEchoBackend {
        fn set_events(&mut self, events: volvoxcode::agent::EventSink) {
            self.events = events;
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> std::result::Result<String, String> {
            unreachable!("ask_structured is used")
        }
        fn ask_structured(
            &mut self,
            _req: &AgentStepRequest,
            on_chunk: &mut dyn FnMut(&str),
        ) -> std::result::Result<AgentStepResponse, String> {
            let n = self
                .turn_counter
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            self.events.emit(AgentEvent::BrowserStage {
                stage: "thinking".into(),
                detail: format!("Gemini Web thinking (2s): step for turn {n}"),
            });
            let reply = format!("Answer for turn {n}");
            on_chunk(&reply);
            Ok(AgentStepResponse {
                text: reply,
                tool_calls: Vec::new(),
                thoughts: Vec::new(),
                timing: StepTiming::default(),
                usage: None,
                finish_reason: Some("stop".into()),
            })
        }
    }

    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory_counter = Arc::clone(&counter);
    let factory: BackendFactory = Arc::new(move |_spec: &RunBackendSpec| {
        Ok(Box::new(StageEchoBackend {
            events: volvoxcode::agent::EventSink::default(),
            turn_counter: Arc::clone(&factory_counter),
        }))
    });

    let core = VolvoxCore::new(store.clone(), factory);
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: PERSONAL_WORKSPACE_ID.into(),
                title: Some("Stage + No Replay".into()),
                profile_id: Some("chat".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: true,
            },
        )
        .unwrap();

    // Turn 1: subscribe after SendInput seq + run_id and verify StageUpdate ("thinking") + Answer 1 arrive.
    let resp1 = core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "stage-turn-1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("First question".into())),
                }],
                busy_policy: pb::BusyPolicy::Steer as i32,
                model_override: None,
            },
            "user_input",
        )
        .unwrap();
    let mut sub1 = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(
                resp1.seq,
            )),
            include_ephemeral: true,
            run_id: resp1.run_id.clone(),
        })
        .unwrap();
    let mut saw_thinking_1 = false;
    let mut turn1_answers = Vec::new();
    while let Some(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub1.recv())
        .await
        .unwrap()
    {
        match ev.payload {
            Some(pb::session_event::Payload::StageUpdate(s)) => {
                if s.stage == "thinking" && s.detail.contains("turn 1") {
                    saw_thinking_1 = true;
                }
            }
            Some(pb::session_event::Payload::ItemAdded(item)) => {
                if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                    if let Some(pb::content_part::Kind::Text(t)) =
                        a.parts.first().and_then(|p| p.kind.as_ref())
                    {
                        turn1_answers.push(t.clone());
                    }
                }
            }
            Some(pb::session_event::Payload::RunChanged(r))
                if r.state == pb::RunState::Completed as i32 =>
            {
                break;
            }
            _ => {}
        }
    }
    assert!(saw_thinking_1, "Turn 1 must deliver StageUpdate(thinking)");
    assert_eq!(turn1_answers, vec!["Answer for turn 1"]);

    // Verify zero-initialized SubscribeSessionRequest (start_from = None) safely defaults to
    // live_only and does NOT backfill Turn 1's durable items.
    let mut live_default_sub = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            ..Default::default()
        })
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(80), live_default_sub.recv())
            .await
            .is_err(),
        "omitted start_from must default to live_only and not replay Turn 1"
    );
    drop(live_default_sub);

    // Turn 2 on the same session: subscribe from resp2.seq + run_id and verify Turn 1 NEVER replays!
    let resp2 = core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "stage-turn-2".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("Second question".into())),
                }],
                busy_policy: pb::BusyPolicy::Steer as i32,
                model_override: None,
            },
            "user_input",
        )
        .unwrap();
    assert!(resp2.seq > resp1.seq);
    // Even if a caller subscribes from after_seq=0 with run_id=resp2.run_id, server-side run
    // filtering guarantees Turn 1's durable AssistantMessage is excluded.
    let mut run2_filtered_sub = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(0)),
            include_ephemeral: false,
            run_id: resp2.run_id.clone(),
        })
        .unwrap();
    let mut sub2 = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(
                resp2.seq,
            )),
            include_ephemeral: true,
            run_id: resp2.run_id.clone(),
        })
        .unwrap();
    let mut saw_thinking_2 = false;
    let mut turn2_chunks = Vec::new();
    let mut turn2_answers = Vec::new();
    while let Some(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub2.recv())
        .await
        .unwrap()
    {
        match ev.payload {
            Some(pb::session_event::Payload::StageUpdate(s)) => {
                if s.stage == "thinking" && s.detail.contains("turn 2") {
                    saw_thinking_2 = true;
                }
            }
            Some(pb::session_event::Payload::TextDelta(d)) => {
                turn2_chunks.push(d.text);
            }
            Some(pb::session_event::Payload::ItemAdded(item)) => {
                if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                    if let Some(pb::content_part::Kind::Text(t)) =
                        a.parts.first().and_then(|p| p.kind.as_ref())
                    {
                        turn2_answers.push(t.clone());
                    }
                }
            }
            Some(pb::session_event::Payload::RunChanged(r))
                if r.state == pb::RunState::Completed as i32 =>
            {
                break;
            }
            _ => {}
        }
    }
    assert!(saw_thinking_2, "Turn 2 must deliver StageUpdate(thinking)");
    assert_eq!(turn2_answers, vec!["Answer for turn 2"]);
    assert!(
        !turn2_chunks.iter().any(|c| c.contains("turn 1")),
        "Turn 2 must not replay Turn 1 ephemeral text deltas: {turn2_chunks:?}"
    );
    let mut filtered_answers = Vec::new();
    while let Some(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), run2_filtered_sub.recv())
        .await
        .unwrap()
    {
        match ev.payload {
            Some(pb::session_event::Payload::ItemAdded(item)) => {
                if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                    if let Some(pb::content_part::Kind::Text(t)) =
                        a.parts.first().and_then(|p| p.kind.as_ref())
                    {
                        filtered_answers.push(t.clone());
                    }
                }
            }
            Some(pb::session_event::Payload::RunChanged(r))
                if r.state == pb::RunState::Completed as i32 =>
            {
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        filtered_answers,
        vec!["Answer for turn 2"],
        "server-side run_id filter must exclude Turn 1 even when after_seq = 0"
    );
}

#[tokio::test]
async fn temp_session_retains_provider_session_for_multiturn_and_recovers_if_tab_lost() {
    use std::{sync::Mutex, time::Duration};
    use volvoxcode::{
        core::{orchestrator::RuntimeToolBridges, service_backend::service_backend_factory},
        domain::{
            Account, Session as ProviderSession, SessionMode, SessionRetention, SessionState,
            TurnRequest, TurnResult,
        },
        provider::ProviderRegistry,
        secrets::SecretStore,
        service::{Backend, Emit, Service},
    };

    #[derive(Clone)]
    struct RecordedCall {
        session_id: Option<String>,
        mode: SessionMode,
        retention: SessionRetention,
        prompt: String,
    }

    struct FakeWebBackend {
        calls: Arc<Mutex<Vec<RecordedCall>>>,
        closed_sessions: Arc<Mutex<Vec<String>>>,
    }

    impl Backend for FakeWebBackend {
        fn provider_info(&self, provider_id: &str) -> Option<volvoxcode::provider::ProviderInfo> {
            ProviderRegistry::with_builtins()
                .resolve(provider_id)
                .ok()
                .map(|p| p.info())
        }

        fn generate(
            &self,
            _account: &Account,
            session: &mut ProviderSession,
            request: &TurnRequest,
            _cancel: volvoxcode::agent::CancelToken,
            _emit: Emit<'_>,
        ) -> volvoxcode::domain::Result<TurnResult> {
            let prompt = request
                .messages
                .iter()
                .flat_map(|m| m.blocks.iter())
                .filter_map(|b| match b {
                    volvoxcode::domain::Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut calls = self.calls.lock().unwrap();
            let turn_num = calls.len() + 1;
            calls.push(RecordedCall {
                session_id: request.session_id.clone(),
                mode: request.mode,
                retention: request.retention,
                prompt,
            });
            drop(calls);

            if session.target_id.is_none() {
                session.target_id = Some(format!("tab-temp-{turn_num}"));
            }
            session.remote_turns += 1;
            Ok(TurnResult {
                session_id: session.id.clone(),
                text: format!("Temp reply {turn_num}"),
                tool_calls: Vec::new(),
                artifacts: Vec::new(),
                model: Some("gemini-pro".into()),
                elapsed_ms: 5,
                usage: None,
                finish_reason: None,
                thoughts: Vec::new(),
                timing: Default::default(),
            })
        }

        fn close(
            &self,
            _account: &Account,
            session: &ProviderSession,
        ) -> volvoxcode::domain::Result<()> {
            self.closed_sessions
                .lock()
                .unwrap()
                .push(session.id.clone());
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .put(
            "local",
            "account",
            "gemini",
            &Account {
                id: "gemini".into(),
                provider: "gemini-web".into(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: None,
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
        )
        .unwrap();
    store.set_active_account_id("gemini").unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let closed_sessions = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(FakeWebBackend {
        calls: Arc::clone(&calls),
        closed_sessions: Arc::clone(&closed_sessions),
    });
    let service = Service::new(store.clone(), backend).unwrap();
    let factory = service_backend_factory(Arc::clone(&service));
    let bridges = Arc::new(RuntimeToolBridges {
        service: Arc::clone(&service),
        browser_control: Arc::new(volvoxcode::browser_control::BrowserControlRegistry::default()),
        secrets: SecretStore::for_home(dir.path()),
    });
    let core = VolvoxCore::new_with_bridges(store.clone(), factory, Some(bridges));

    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: PERSONAL_WORKSPACE_ID.into(),
                title: Some("Temp Multi-turn".into()),
                profile_id: Some("chat".into()),
                model: Some(pb::ModelSelection {
                    account_id: "gemini".into(),
                    model: None,
                    thinking: None,
                }),
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: true,
            },
        )
        .unwrap();

    let send_and_wait = |key: &str, text: &str| {
        let core = Arc::clone(&core);
        let sid = session.id.clone();
        let key = key.to_string();
        let text = text.to_string();
        async move {
            let resp = core
                .orchestrator
                .send_input(
                    pb::SendInputRequest {
                        session_id: sid.clone(),
                        idempotency_key: key,
                        origin: None,
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text(text)),
                        }],
                        busy_policy: pb::BusyPolicy::Steer as i32,
                        model_override: None,
                    },
                    "user_input",
                )
                .unwrap();
            let mut sub = core
                .session_bus
                .subscribe(pb::SubscribeSessionRequest {
                    session_id: sid,
                    start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
                    include_ephemeral: false,
                    run_id: resp.run_id.clone(),
                })
                .unwrap();
            while let Some(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
            {
                if let Some(pb::session_event::Payload::RunChanged(r)) = ev.payload {
                    if r.state == pb::RunState::Completed as i32 {
                        return;
                    }
                }
            }
            panic!("run did not complete");
        }
    };

    // Turn 1: creates a retained Temporary provider session and persists provider_session_id.
    send_and_wait("temp-mt-1", "Remember my name is Alice").await;
    let first_psid = store
        .get_session_provider_session_id(&session.id)
        .unwrap()
        .expect("Turn 1 must persist provider_session_id for /temp multi-turn");
    assert!(
        closed_sessions.lock().unwrap().is_empty(),
        "/temp session tab must stay open after Turn 1"
    );

    // Turn 2: reuses the SAME temporary provider_session_id without re-pasting [PRIOR_CONVERSATION].
    send_and_wait("temp-mt-2", "What is my name?").await;
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].mode, SessionMode::Temporary);
        assert_eq!(recorded[0].retention, SessionRetention::Retain);
        assert_eq!(recorded[0].session_id, None);
        assert_eq!(recorded[1].mode, SessionMode::Temporary);
        assert_eq!(recorded[1].retention, SessionRetention::Retain);
        assert_eq!(
            recorded[1].session_id.as_deref(),
            Some(first_psid.as_str()),
            "Turn 2 must continue directly on the same temporary provider session"
        );
        assert!(
            !recorded[1].prompt.contains("[PRIOR_CONVERSATION]"),
            "live temp tab must not re-paste prior conversation: {}",
            recorded[1].prompt
        );
    }

    // Simulate the temporary tab being evicted/closed externally: Turn 3 should recover cleanly
    // by clearing the dead provider_session_id and injecting [PRIOR_CONVERSATION] into a new temp tab.
    let mut dead: ProviderSession = store.get("local", "session", &first_psid).unwrap();
    dead.target_id = None;
    dead.state = SessionState::Invalidated;
    store.put("local", "session", &dead.id, &dead).unwrap();

    send_and_wait("temp-mt-3", "Are you still there?").await;
    let recovered_psid = store
        .get_session_provider_session_id(&session.id)
        .unwrap()
        .expect("Turn 3 must persist the recovered temporary provider session");
    assert_ne!(recovered_psid, first_psid);
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[2].session_id, None);
        assert_eq!(recorded[2].mode, SessionMode::Temporary);
        assert!(
            recorded[2].prompt.contains("[PRIOR_CONVERSATION]")
                && recorded[2].prompt.contains("Remember my name is Alice")
                && recorded[2].prompt.contains("Temp reply 1"),
            "recovered temp session must replay prior history when tab was lost: {}",
            recorded[2].prompt
        );
    }

    // Deleting the /temp session releases the retained provider session.
    core.delete_session(&CallerIdentity::LocalOwner, &session.id)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        closed_sessions.lock().unwrap().contains(&recovered_psid),
        "deleting /temp session must close its retained provider session"
    );
}

#[tokio::test]
async fn web_session_omits_system_prompt_when_digest_matches_and_resends_on_change() {
    use std::sync::Mutex;
    use std::time::Duration;
    use volvoxcode::{
        core::{orchestrator::RuntimeToolBridges, service_backend::service_backend_factory},
        domain::{Account, Session as ProviderSession, SessionState, TurnRequest, TurnResult},
        provider::ProviderRegistry,
        secrets::SecretStore,
        service::{Backend, Emit, Service},
    };

    #[derive(Clone)]
    struct RecordedTurn {
        inline_prompt: String,
        attached_prompt: Option<String>,
    }

    struct CapturingWebBackend {
        store: Store,
        turns: Arc<Mutex<Vec<RecordedTurn>>>,
    }

    impl Backend for CapturingWebBackend {
        fn provider_info(&self, provider_id: &str) -> Option<volvoxcode::provider::ProviderInfo> {
            ProviderRegistry::with_builtins()
                .resolve(provider_id)
                .ok()
                .map(|p| p.info())
        }

        fn generate(
            &self,
            account: &Account,
            session: &mut ProviderSession,
            request: &TurnRequest,
            _cancel: volvoxcode::agent::CancelToken,
            _emit: Emit<'_>,
        ) -> volvoxcode::domain::Result<TurnResult> {
            let inline_prompt = request
                .messages
                .iter()
                .flat_map(|m| m.blocks.iter())
                .filter_map(|b| match b {
                    volvoxcode::domain::Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let attached_prompt = request.artifacts.first().and_then(|art_id| {
                self.store
                    .artifact_bytes(&account.id, art_id)
                    .ok()
                    .and_then(|(_, bytes)| String::from_utf8(bytes).ok())
            });
            let mut turns = self.turns.lock().unwrap();
            let turn_num = turns.len() + 1;
            turns.push(RecordedTurn {
                inline_prompt,
                attached_prompt,
            });
            drop(turns);

            if session.remote_url.is_none() {
                session.remote_url = Some(format!("https://gemini.google.com/app/chat-{turn_num}"));
            }
            session.remote_turns += 1;
            Ok(TurnResult {
                session_id: session.id.clone(),
                text: format!("Reply {turn_num}"),
                tool_calls: Vec::new(),
                artifacts: Vec::new(),
                model: Some("gemini-pro".into()),
                elapsed_ms: 5,
                usage: None,
                finish_reason: None,
                thoughts: Vec::new(),
                timing: Default::default(),
            })
        }

        fn close(
            &self,
            _account: &Account,
            _session: &ProviderSession,
        ) -> volvoxcode::domain::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .put(
            "local",
            "account",
            "gemini",
            &Account {
                id: "gemini".into(),
                provider: "gemini-web".into(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: None,
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
        )
        .unwrap();
    store.set_active_account_id("gemini").unwrap();

    let turns = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(CapturingWebBackend {
        store: store.clone(),
        turns: Arc::clone(&turns),
    });
    let service = Service::new(store.clone(), backend).unwrap();
    let factory = service_backend_factory(Arc::clone(&service));
    let bridges = Arc::new(RuntimeToolBridges {
        service: Arc::clone(&service),
        browser_control: Arc::new(volvoxcode::browser_control::BrowserControlRegistry::default()),
        secrets: SecretStore::for_home(dir.path()),
    });
    let core = VolvoxCore::new_with_bridges(store.clone(), factory, Some(bridges));

    let ws = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "digest-ws".into(),
            root_path: Some(dir.path().display().to_string()),
            ..Default::default()
        })
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("Coding Multi-turn".into()),
                profile_id: Some("coding".into()),
                model: Some(pb::ModelSelection {
                    account_id: "gemini".into(),
                    model: None,
                    thinking: None,
                }),
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    let send_and_wait = |key: &str, text: &str| {
        let core = Arc::clone(&core);
        let sid = session.id.clone();
        let key = key.to_string();
        let text = text.to_string();
        async move {
            let resp = core
                .orchestrator
                .send_input(
                    pb::SendInputRequest {
                        session_id: sid.clone(),
                        idempotency_key: key,
                        origin: None,
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text(text)),
                        }],
                        busy_policy: pb::BusyPolicy::Steer as i32,
                        model_override: None,
                    },
                    "user_input",
                )
                .unwrap();
            let mut sub = core
                .session_bus
                .subscribe(pb::SubscribeSessionRequest {
                    session_id: sid,
                    start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
                    include_ephemeral: false,
                    run_id: resp.run_id.clone(),
                })
                .unwrap();
            while let Some(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
            {
                if let Some(pb::session_event::Payload::RunChanged(r)) = ev.payload {
                    if r.state == pb::RunState::Completed as i32 {
                        return;
                    }
                }
            }
            panic!("run did not complete");
        }
    };

    // Turn 1: full system prompt is sent inline (within gemini-web's first-turn budget)
    // and prompt_digest is saved.
    send_and_wait("pd-1", "First coding task").await;
    let d1 = store
        .get_session_prompt_digest(&session.id)
        .unwrap()
        .expect("Turn 1 must persist prompt_digest");
    let first_psid = store
        .get_session_provider_session_id(&session.id)
        .unwrap()
        .expect("Turn 1 must persist provider_session_id");
    {
        let recorded = turns.lock().unwrap();
        let body = recorded[0]
            .attached_prompt
            .as_deref()
            .unwrap_or(&recorded[0].inline_prompt);
        assert!(body.contains("Workspace:"));
        assert!(body.contains("[TOOLS]\n"));
        assert!(body.contains("First coding task"));
    }

    // Turn 2: same config & live web session -> full system prompt is omitted, user text + compact
    // web format reminder are sent inline (no prompt attachment).
    send_and_wait("pd-2", "Second follow-up").await;
    assert_eq!(
        store.get_session_prompt_digest(&session.id).unwrap(),
        Some(d1.clone())
    );
    {
        let recorded = turns.lock().unwrap();
        assert!(recorded[1].attached_prompt.is_none());
        assert!(recorded[1]
            .inline_prompt
            .starts_with("Second follow-up\n\nFormat note:"));
        assert!(recorded[1].inline_prompt.contains("\"tool_calls\""));
        assert!(!recorded[1].inline_prompt.contains("Workspace:"));
        assert!(!recorded[1].inline_prompt.contains("[TOOLS]\n"));
        assert!(!recorded[1].inline_prompt.contains("read_file"));
    }

    // Turn 3: workspace instructions change -> digest changes -> full system prompt is re-sent.
    store
        .update_workspace(pb::UpdateWorkspaceRequest {
            id: ws.id.clone(),
            instructions: Some("Always respond in Korean.".into()),
            ..Default::default()
        })
        .unwrap();
    send_and_wait("pd-3", "Third turn after instructions change").await;
    let d3 = store
        .get_session_prompt_digest(&session.id)
        .unwrap()
        .expect("Turn 3 must update prompt_digest");
    assert_ne!(d3, d1);
    {
        let recorded = turns.lock().unwrap();
        let body = recorded[2]
            .attached_prompt
            .as_deref()
            .unwrap_or(&recorded[2].inline_prompt);
        assert!(body.contains("Workspace:"));
        assert!(body.contains("[TOOLS]"));
        assert!(body.contains("Always respond in Korean."));
        assert!(body.contains("Third turn after instructions change"));
    }

    // Turn 4: provider session is invalidated -> fresh remote session re-sends full system prompt.
    let mut dead: ProviderSession = store.get("local", "session", &first_psid).unwrap();
    dead.state = SessionState::Invalidated;
    store.put("local", "session", &dead.id, &dead).unwrap();
    send_and_wait("pd-4", "Fourth turn after session reset").await;
    {
        let recorded = turns.lock().unwrap();
        let body = recorded[3]
            .attached_prompt
            .as_deref()
            .unwrap_or(&recorded[3].inline_prompt);
        assert!(body.contains("Workspace:"));
        assert!(body.contains("[TOOLS]"));
        assert!(body.contains("[PRIOR_CONVERSATION]"));
        assert!(body.contains("Fourth turn after session reset"));
    }
}

#[tokio::test]
async fn session_service_get_timeline_item_lookup_not_found_and_permission_denied() {
    use prost::Message;

    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let svc = Service::new(store.clone(), Arc::new(WebBackend::new(store.clone()))).unwrap();
    let host = Host::workspace_with_service(svc, None, None, None).unwrap();

    let ws_a = host
        .core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "WS-A".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: None,
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let ws_b = host
        .core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "WS-B".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: None,
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let session = host
        .core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws_a.id.clone(),
                title: Some("Hydration test".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    let full_output = "full_tool_output_".repeat(1_000);
    let stored = store
        .append_timeline_item(pb::TimelineItem {
            id: String::new(),
            session_id: session.id.clone(),
            seq: 0,
            run_id: None,
            created_at_ms: 100,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "toolu_abc".into(),
                    tool_name: "read_file".into(),
                    args_json: r#"{"path":"src/main.rs"}"#.into(),
                    ok: true,
                    output: full_output.clone(),
                    artifacts: vec![],
                    elapsed_ms: 42,
                    pruned: false,
                    cancelled: false,
                    call_index: 2,
                    subagent: None,
                    summary: None,
                },
            )),
        })
        .unwrap();

    // 1. Happy path via Host GetTimelineItem
    let req_bytes = pb::TimelineItemRef {
        session_id: session.id.clone(),
        item_id: stored.id.clone(),
    }
    .encode_to_vec();
    let resp_bytes = host
        .dispatch_as(
            &CallerIdentity::LocalOwner,
            "/volvox.v1.SessionService/GetTimelineItem",
            req_bytes.clone(),
        )
        .await
        .unwrap();
    let fetched = pb::TimelineItem::decode(resp_bytes.as_slice()).unwrap();
    assert_eq!(fetched.id, stored.id);
    match fetched.body {
        Some(pb::timeline_item::Body::ToolExecution(exec)) => {
            assert_eq!(exec.output, full_output);
            assert_eq!(exec.call_index, 2);
            assert_eq!(exec.call_id, "toolu_abc");
        }
        other => panic!("expected ToolExecution, got {other:?}"),
    }

    // 1b. SubagentTrace roundtrip through SQLite + GetTimelineItem
    let stored_sub = store
        .append_timeline_item(pb::TimelineItem {
            id: String::new(),
            session_id: session.id.clone(),
            seq: 0,
            run_id: None,
            created_at_ms: 101,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 2,
                    call_id: "s2_c0".into(),
                    tool_name: "spawn_agent".into(),
                    args_json: r#"{"mode":"explore","label":"Audit","task":"check"}"#.into(),
                    ok: true,
                    output: "Summary text".into(),
                    artifacts: vec![],
                    elapsed_ms: 120,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    summary: Some("explore · 1 tool · 120ms".into()),
                    subagent: Some(pb::SubagentTrace {
                        subagent_id: "sub_rt".into(),
                        mode: "explore".into(),
                        label: "Audit".into(),
                        resolved_model: "gemini/flash".into(),
                        fallback_reason: None,
                        steps_used: 1,
                        max_steps: 8,
                        final_status: "completed".into(),
                        usage: None,
                        files_changed: vec![],
                        children: vec![pb::ToolExecutionItem {
                            step: 1,
                            call_id: "s2_c0/s1_c0".into(),
                            tool_name: "read_file".into(),
                            args_json: r#"{"path":"src/main.rs"}"#.into(),
                            ok: true,
                            output: "fn main() {}".into(),
                            artifacts: vec![],
                            elapsed_ms: 5,
                            pruned: false,
                            cancelled: false,
                            call_index: 0,
                            subagent: None,
                            summary: Some("1 lines (of 1)".into()),
                        }],
                        thoughts: vec![],
                    }),
                },
            )),
        })
        .unwrap();
    let sub_req = pb::TimelineItemRef {
        session_id: session.id.clone(),
        item_id: stored_sub.id.clone(),
    }
    .encode_to_vec();
    let sub_resp = host
        .dispatch_as(
            &CallerIdentity::LocalOwner,
            "/volvox.v1.SessionService/GetTimelineItem",
            sub_req,
        )
        .await
        .unwrap();
    let fetched_sub = pb::TimelineItem::decode(sub_resp.as_slice()).unwrap();
    match fetched_sub.body {
        Some(pb::timeline_item::Body::ToolExecution(exec)) => {
            assert_eq!(exec.summary.as_deref(), Some("explore · 1 tool · 120ms"));
            let sub = exec.subagent.expect("SubagentTrace must roundtrip");
            assert_eq!(sub.subagent_id, "sub_rt");
            assert_eq!(sub.children.len(), 1);
            assert_eq!(sub.children[0].call_id, "s2_c0/s1_c0");
            assert_eq!(sub.children[0].summary.as_deref(), Some("1 lines (of 1)"));
        }
        other => panic!("expected ToolExecution with SubagentTrace, got {other:?}"),
    }

    // 2. Missing item_id -> NotFound
    let missing_bytes = pb::TimelineItemRef {
        session_id: session.id.clone(),
        item_id: "nonexistent_item".into(),
    }
    .encode_to_vec();
    let err = host
        .dispatch_as(
            &CallerIdentity::LocalOwner,
            "/volvox.v1.SessionService/GetTimelineItem",
            missing_bytes,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, volvoxcode::domain::ErrorCode::NotFound);

    // 3. Principal scoped only to WS-B -> PermissionDenied on WS-A session
    let created = store
        .create_principal(pb::CreatePrincipalRequest {
            kind: pb::PrincipalKind::PairedDevice as i32,
            label: "WS-B only".into(),
            scopes: Some(pb::PrincipalScopes {
                workspace_ids: vec![ws_b.id.clone()],
                allow_all_workspaces: false,
                allow_approvals: false,
                allow_admin: false,
            }),
        })
        .unwrap();
    let verified = store
        .verify_principal_token(&created.bearer_token)
        .unwrap()
        .unwrap();
    let err = host
        .dispatch_as(
            &CallerIdentity::Principal(verified),
            "/volvox.v1.SessionService/GetTimelineItem",
            req_bytes,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, volvoxcode::domain::ErrorCode::PermissionDenied);
}

#[tokio::test]
async fn spawn_agent_explore_with_service_backend_runs_without_tokio_context_panic() {
    use std::{sync::Mutex, time::Duration};
    use volvoxcode::{
        core::{orchestrator::RuntimeToolBridges, service_backend::service_backend_factory},
        domain::{Account, Session as ProviderSession, TurnRequest, TurnResult},
        provider::ProviderRegistry,
        secrets::SecretStore,
        service::{Backend, Emit, Service},
    };

    type RecordedSubagentCalls = Arc<Mutex<Vec<(Option<String>, String)>>>;

    struct SubagentFlowBackend {
        calls: RecordedSubagentCalls,
        closed_sessions: Arc<Mutex<Vec<String>>>,
    }

    impl Backend for SubagentFlowBackend {
        fn provider_info(&self, provider_id: &str) -> Option<volvoxcode::provider::ProviderInfo> {
            ProviderRegistry::with_builtins()
                .resolve(provider_id)
                .ok()
                .map(|p| p.info())
        }

        fn generate(
            &self,
            _account: &Account,
            session: &mut ProviderSession,
            request: &TurnRequest,
            _cancel: volvoxcode::agent::CancelToken,
            _emit: Emit<'_>,
        ) -> volvoxcode::domain::Result<TurnResult> {
            let prompt = request
                .messages
                .iter()
                .flat_map(|m| m.blocks.iter())
                .filter_map(|b| match b {
                    volvoxcode::domain::Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut calls = self.calls.lock().unwrap();
            let turn_num = calls.len() + 1;
            calls.push((request.session_id.clone(), prompt.clone()));
            drop(calls);

            if session.target_id.is_none() {
                session.target_id = Some(format!("tab-sub-{turn_num}"));
            }
            session.remote_turns += 1;

            let text = match turn_num {
                1 => r#"```json
{"tool_calls": [{"tool": "spawn_agent", "args": {"task": "Inspect workspace files", "mode": "explore", "label": "Inspect"}}]}
```"#.to_string(),
                2 => "Subagent explored workspace cleanly.".to_string(),
                _ => "Parent finished after subagent.".to_string(),
            };
            Ok(TurnResult {
                session_id: session.id.clone(),
                text,
                tool_calls: Vec::new(),
                artifacts: Vec::new(),
                model: Some("gemini-pro".into()),
                elapsed_ms: 5,
                usage: None,
                finish_reason: None,
                thoughts: Vec::new(),
                timing: Default::default(),
            })
        }

        fn close(
            &self,
            _account: &Account,
            session: &ProviderSession,
        ) -> volvoxcode::domain::Result<()> {
            self.closed_sessions
                .lock()
                .unwrap()
                .push(session.id.clone());
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .put(
            "local",
            "account",
            "gemini",
            &Account {
                id: "gemini".into(),
                provider: "gemini-web".into(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: None,
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
        )
        .unwrap();
    store.set_active_account_id("gemini").unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let closed_sessions = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(SubagentFlowBackend {
        calls: Arc::clone(&calls),
        closed_sessions: Arc::clone(&closed_sessions),
    });
    let service = Service::new(store.clone(), backend).unwrap();
    let factory = service_backend_factory(Arc::clone(&service));
    let bridges = Arc::new(RuntimeToolBridges {
        service: Arc::clone(&service),
        browser_control: Arc::new(volvoxcode::browser_control::BrowserControlRegistry::default()),
        secrets: SecretStore::for_home(dir.path()),
    });
    let core = VolvoxCore::new_with_bridges(store.clone(), factory, Some(bridges));

    let ws = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "subagent-ws".into(),
            root_path: Some(dir.path().display().to_string()),
            ..Default::default()
        })
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("Subagent Explore Test".into()),
                profile_id: Some("coding".into()),
                model: Some(pb::ModelSelection {
                    account_id: "gemini".into(),
                    model: None,
                    thinking: None,
                }),
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    let resp = core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "subagent-explore-1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("Delegate exploration".into())),
                }],
                busy_policy: pb::BusyPolicy::Steer as i32,
                model_override: None,
            },
            "user_input",
        )
        .unwrap();

    let mut sub = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
            include_ephemeral: false,
            run_id: resp.run_id.clone(),
        })
        .unwrap();

    let mut saw_spawn_ok = false;
    let mut completed = false;
    while let Some(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .unwrap()
    {
        match ev.payload {
            Some(pb::session_event::Payload::ItemAdded(item)) => {
                if let Some(pb::timeline_item::Body::ToolExecution(exec)) = item.body {
                    if exec.tool_name == "spawn_agent" {
                        assert!(
                            exec.ok,
                            "spawn_agent must succeed without panicking, got: {}",
                            exec.output
                        );
                        assert!(
                            exec.output.contains("Subagent explored workspace cleanly."),
                            "unexpected spawn_agent output: {}",
                            exec.output
                        );
                        saw_spawn_ok = true;
                    }
                }
            }
            Some(pb::session_event::Payload::RunChanged(r))
                if r.state == pb::RunState::Completed as i32 =>
            {
                completed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(completed, "parent run did not complete");
    assert!(
        saw_spawn_ok,
        "did not observe successful spawn_agent tool execution"
    );

    // Child one-shot provider session must be closed when ServiceAgentBackend drops.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        closed_sessions.lock().unwrap().len(),
        1,
        "one-shot subagent provider session must be closed on drop"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_permission_gateway_remote_guard_pending_reeval_and_mcp_persistence() {
    use volvoxcode::agent::{
        compute_always_allow_hint,
        sandbox::{ExecutionPolicy, LivePolicy},
        PermissionDecision, PolicyScope, ToolCallRequest,
    };
    use volvoxcode::core::model::{PACK_BROWSER, PACK_SHELL};
    use volvoxcode::tools::SubagentMode;

    let tmp = tempfile::tempdir().unwrap();
    let ws_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let store = Store::open(&tmp.path().join("home")).unwrap();

    let factory: BackendFactory = Arc::new(|_spec: &RunBackendSpec| {
        Ok(Box::new(MockEchoBackend {
            reply: "ok".into(),
            ask_user_first: false,
            asked: false,
            emit_thought: false,
            gate: None,
        }))
    });
    let core = VolvoxCore::new(store.clone(), factory);

    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "perm-test".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(ws_dir.to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("perm".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    let run = store
        .create_run(&session.id, "test", &pb::InputOrigin::default())
        .unwrap();

    // --- Scenario 6: Remote non-LocalOwner guard on RespondInteraction ---
    let unsandboxed_call = pb::ProposedToolCall {
        call_id: "s1_c0".into(),
        tool_name: "run_shell".into(),
        args_json: json!({"command": "docker ps", "unsandboxed": true}).to_string(),
        summary: "run_shell docker ps".into(),
        escalation_kind: pb::EscalationKind::UnsandboxedCommand as i32,
        target_resource: None,
        risk_warning: Some("unsandboxed".into()),
    };
    let ix_unsand = store
        .create_interaction(pb::Interaction {
            id: "ix_unsand_1".into(),
            workspace_id: ws.id.clone(),
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 1,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![unsandboxed_call],
                    source_label: None,
                    parent_call_id: None,
                    subagent_id: None,
                    step: 1,
                    subagent_mode: None,
                    always_allow: None,
                },
            )),
            resolution: None,
        })
        .unwrap();

    let remote_caller = CallerIdentity::Principal(pb::Principal {
        id: "p_remote".into(),
        label: "remote".into(),
        kind: pb::PrincipalKind::PairedDevice as i32,
        scopes: Some(pb::PrincipalScopes {
            workspace_ids: vec![ws.id.clone()],
            allow_approvals: true,
            allow_admin: false,
            allow_all_workspaces: false,
        }),
        ..Default::default()
    });

    // Remote caller attempting confirm_unsandboxed=true must be rejected BEFORE CAS.
    let err = core
        .respond_interaction(
            &remote_caller,
            pb::RespondInteractionRequest {
                interaction_id: ix_unsand.id.clone(),
                actor: None,
                decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                    pb::ToolApprovalDecision {
                        action: pb::ApprovalAction::AllowOnce as i32,
                        confirm_unsandboxed: true,
                        ..Default::default()
                    },
                )),
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert_eq!(
        store.get_interaction(&ix_unsand.id).unwrap().state,
        pb::InteractionState::Pending as i32,
        "failed auth guard must not mutate CAS state"
    );

    // Remote caller attempting grant.write_paths must also be rejected BEFORE CAS.
    let edit_call = pb::ProposedToolCall {
        call_id: "s1_c0".into(),
        tool_name: "edit_file".into(),
        args_json: json!({"path": "/etc/hosts"}).to_string(),
        summary: "edit_file /etc/hosts".into(),
        escalation_kind: pb::EscalationKind::ExternalWritePath as i32,
        target_resource: Some("/etc/hosts".into()),
        risk_warning: None,
    };
    let ix_write = store
        .create_interaction(pb::Interaction {
            id: "ix_write_1".into(),
            workspace_id: ws.id.clone(),
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 2,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![edit_call],
                    source_label: None,
                    parent_call_id: None,
                    subagent_id: None,
                    step: 1,
                    subagent_mode: None,
                    always_allow: None,
                },
            )),
            resolution: None,
        })
        .unwrap();
    let err_write = core
        .respond_interaction(
            &remote_caller,
            pb::RespondInteractionRequest {
                interaction_id: ix_write.id.clone(),
                actor: None,
                decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                    pb::ToolApprovalDecision {
                        action: pb::ApprovalAction::AllowSession as i32,
                        grant: Some(pb::PolicyGrant {
                            write_paths: vec!["/etc".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
            },
        )
        .unwrap_err();
    assert_eq!(err_write.code, ErrorCode::PermissionDenied);
    assert_eq!(
        store.get_interaction(&ix_write.id).unwrap().state,
        pb::InteractionState::Pending as i32
    );

    // --- Scenario 7: MCP tool AllowSession persists to auto_approve_tools ---
    let mut with_mcp = ExecutionPolicy::default_coding();
    with_mcp.set_pack("mcp:github", true);
    core.update_session(
        &CallerIdentity::LocalOwner,
        pb::UpdateSessionRequest {
            id: session.id.clone(),
            policy_override: Some(with_mcp.to_proto()),
            ..Default::default()
        },
    )
    .unwrap();

    let mcp_call = pb::ProposedToolCall {
        call_id: "s1_c0".into(),
        tool_name: "mcp__github__list_issues".into(),
        args_json: json!({"repo": "volvox/code"}).to_string(),
        summary: "mcp__github__list_issues".into(),
        escalation_kind: pb::EscalationKind::ToolExecution as i32,
        target_resource: None,
        risk_warning: None,
    };
    let mcp_hint = compute_always_allow_hint(std::slice::from_ref(&mcp_call), &Default::default());
    assert!(mcp_hint.is_some());
    let ix_mcp = store
        .create_interaction(pb::Interaction {
            id: "ix_mcp_1".into(),
            workspace_id: ws.id.clone(),
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 3,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![mcp_call],
                    source_label: None,
                    parent_call_id: None,
                    subagent_id: None,
                    step: 1,
                    subagent_mode: None,
                    always_allow: mcp_hint,
                },
            )),
            resolution: None,
        })
        .unwrap();

    // Respond with AllowSession and grant=None -> server synthesizes from always_allow!
    core.respond_interaction(
        &CallerIdentity::LocalOwner,
        pb::RespondInteractionRequest {
            interaction_id: ix_mcp.id.clone(),
            actor: None,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::AllowSession as i32,
                    grant: None,
                    ..Default::default()
                },
            )),
        },
    )
    .unwrap();

    // Reload session from SQLite (next turn!) and verify mcp__github__list_issues is auto-approved.
    let reloaded_session = store.get_session(&session.id).unwrap();
    let persisted_pol =
        ExecutionPolicy::from_proto(reloaded_session.policy_override.as_ref().unwrap());
    assert!(persisted_pol.is_tool_auto_approved("mcp__github__list_issues"));
    assert!(!persisted_pol.is_tool_auto_approved("mcp__github__delete_repo"));
    let next_turn_live = LivePolicy::new(persisted_pol);
    assert_eq!(
        next_turn_live.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "mcp__github__list_issues".into(),
            args: json!({}),
        }),
        PermissionDecision::Allow
    );
    assert_eq!(
        next_turn_live.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "mcp__github__delete_repo".into(),
            args: json!({}),
        }),
        PermissionDecision::Ask
    );

    // --- Scenarios 1, 2, 5: Live subagent relaxation, tightening, and yolo invariant ---
    let parent_live = LivePolicy::new(ExecutionPolicy::default_coding());
    let explore_view = parent_live.scoped(PolicyScope::Subagent(SubagentMode::Explore));
    let verify_view = parent_live.scoped(PolicyScope::Subagent(SubagentMode::Verify));

    // Scenario 1: parent +auto:browser -> explore's browser_fetch auto-allows, browser_control denied
    let mut pol_relax = parent_live.root_snapshot();
    pol_relax.set_pack_auto_approved(PACK_BROWSER, true);
    parent_live.replace_root(pol_relax);
    assert_eq!(
        explore_view.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "browser_fetch".into(),
            args: json!({"url": "https://example.com"}),
        }),
        PermissionDecision::Allow
    );
    assert!(matches!(
        explore_view.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "browser_control".into(),
            args: json!({"action": "help"}),
        }),
        PermissionDecision::Deny { .. }
    ));

    // Scenario 2: parent -shell -> verify's run_shell immediately denied
    let mut pol_tight = parent_live.root_snapshot();
    pol_tight.set_pack(PACK_SHELL, false);
    parent_live.replace_root(pol_tight);
    assert!(matches!(
        verify_view.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "run_shell".into(),
            args: json!({"command": "cargo test"}),
        }),
        PermissionDecision::Deny { .. }
    ));

    // Scenario 5: parent switches to yolo -> explore remains ReadOnly / NetOff / no edit/shell/browser_control
    parent_live.replace_root(ExecutionPolicy::yolo());
    let eff_explore = explore_view.effective();
    assert_eq!(
        eff_explore.sandbox.mode,
        volvoxcode::agent::sandbox::SandboxMode::ReadOnly
    );
    assert_eq!(
        eff_explore.sandbox.network.shell_mode,
        volvoxcode::agent::sandbox::NetworkMode::Off
    );
    assert!(matches!(
        explore_view.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "edit_file".into(),
            args: json!({}),
        }),
        PermissionDecision::Deny { .. }
    ));
    assert!(matches!(
        explore_view.evaluate_call(&ToolCallRequest {
            call_id: None,
            tool: "browser_control".into(),
            args: json!({}),
        }),
        PermissionDecision::Deny { .. }
    ));
}

struct CancelOnDrop(volvoxcode::agent::CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn wait_for_session_updated_auto_approved(
    rx: &mut tokio::sync::mpsc::Receiver<volvoxcode::domain::Result<pb::SessionEvent>>,
    pack: &str,
) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(Ok(ev))) => {
                if let Some(pb::session_event::Payload::SessionUpdated(s)) = ev.payload {
                    if s.policy_override
                        .as_ref()
                        .map(volvoxcode::agent::sandbox::ExecutionPolicy::from_proto)
                        .is_some_and(|p| p.is_pack_auto_approved(pack))
                    {
                        return true;
                    }
                }
            }
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return false,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_approvals_auto_resolve_on_live_relaxation_and_tightening() {
    use std::time::Duration;
    use volvoxcode::agent::sandbox::ExecutionPolicy;
    use volvoxcode::core::model::{PACK_BROWSER, PACK_SHELL};

    let tmp = tempfile::tempdir().unwrap();
    let ws_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let store = Store::open(&tmp.path().join("home")).unwrap();

    // Hold the active run open with a sticky CancelToken gate so orchestrator has an active LivePolicy.
    let gate = volvoxcode::agent::CancelToken::new();
    let gate_clone = gate.clone();
    let factory: BackendFactory = Arc::new(move |_spec: &RunBackendSpec| {
        Ok(Box::new(MockEchoBackend {
            reply: "done".into(),
            ask_user_first: false,
            asked: false,
            emit_thought: false,
            gate: Some(gate_clone.clone()),
        }))
    });
    let core = VolvoxCore::new(store.clone(), factory);
    let _gate_guard = CancelOnDrop(gate.clone());

    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "reeval-test".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(ws_dir.to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("reeval".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    // Start an active run so `orchestrator.active_policy(&session.id)` is live.
    let send_resp = core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "k1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("hold".into())),
                }],
                busy_policy: pb::BusyPolicy::Reject as i32,
                model_override: None,
            },
            "test",
        )
        .unwrap();
    let run_id = send_resp.run_id.unwrap();

    // Wait briefly for `run_blocking` to attach `LivePolicy` to `active`.
    for _ in 0..50 {
        if core.orchestrator.active_policy(&session.id).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(core.orchestrator.active_policy(&session.id).is_some());

    // Scenario 3: Two parallel explore subagents waiting on browser_fetch.
    let mk_browser_ix = |id: &str| {
        let call = pb::ProposedToolCall {
            call_id: "s1_c0".into(),
            tool_name: "browser_fetch".into(),
            args_json: json!({"url": "https://example.com"}).to_string(),
            summary: "browser_fetch".into(),
            escalation_kind: pb::EscalationKind::ToolExecution as i32,
            target_resource: None,
            risk_warning: None,
        };
        let hint = volvoxcode::agent::compute_always_allow_hint(
            std::slice::from_ref(&call),
            &Default::default(),
        );
        store
            .create_interaction(pb::Interaction {
                id: id.into(),
                workspace_id: ws.id.clone(),
                session_id: session.id.clone(),
                run_id: run_id.clone(),
                state: pb::InteractionState::Pending as i32,
                created_at_ms: 10,
                expires_at_ms: None,
                prompt: Some(pb::interaction::Prompt::ToolApproval(
                    pb::ToolApprovalPrompt {
                        calls: vec![call],
                        source_label: Some("subagent: worker".into()),
                        parent_call_id: Some("s1_c0".into()),
                        subagent_id: Some("sub_1".into()),
                        step: 1,
                        subagent_mode: Some(pb::SubagentMode::Explore as i32),
                        always_allow: hint,
                    },
                )),
                resolution: None,
            })
            .unwrap()
    };
    let ix1 = mk_browser_ix("ix_sub_b1");
    let ix2 = mk_browser_ix("ix_sub_b2");

    // Respond [A] Session (web fetch) on ix1 -> ix2 must be auto-approved immediately!
    core.respond_interaction(
        &CallerIdentity::LocalOwner,
        pb::RespondInteractionRequest {
            interaction_id: ix1.id.clone(),
            actor: None,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::AllowSession as i32,
                    grant: None,
                    ..Default::default()
                },
            )),
        },
    )
    .unwrap();

    let ix2_after = store.get_interaction(&ix2.id).unwrap();
    assert_eq!(ix2_after.state, pb::InteractionState::Resolved as i32);
    let res2 = ix2_after.resolution.unwrap();
    assert_eq!(res2.resolved_by.unwrap().channel_id, "system:policy");
    match res2.decision {
        Some(pb::interaction_resolution::Decision::ToolApproval(d)) => {
            assert_eq!(d.action, pb::ApprovalAction::AllowOnce as i32);
        }
        other => panic!("expected auto-approved ToolApproval, got {other:?}"),
    }

    // Scenario 4: Pending shell prompt is auto-denied when parent calls update_session(-shell).
    let ix_shell = store
        .create_interaction(pb::Interaction {
            id: "ix_shell_tight".into(),
            workspace_id: ws.id.clone(),
            session_id: session.id.clone(),
            run_id: run_id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 11,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![pb::ProposedToolCall {
                        call_id: "s2_c0".into(),
                        tool_name: "run_shell".into(),
                        args_json: json!({"command": "cargo test"}).to_string(),
                        summary: "run_shell cargo test".into(),
                        escalation_kind: pb::EscalationKind::ToolExecution as i32,
                        target_resource: None,
                        risk_warning: None,
                    }],
                    source_label: None,
                    parent_call_id: None,
                    subagent_id: None,
                    step: 2,
                    subagent_mode: Some(pb::SubagentMode::Verify as i32),
                    always_allow: None,
                },
            )),
            resolution: None,
        })
        .unwrap();

    let mut no_shell = ExecutionPolicy::default_coding();
    no_shell.set_pack_auto_approved(PACK_BROWSER, true);
    no_shell.set_pack(PACK_SHELL, false);
    core.update_session(
        &CallerIdentity::LocalOwner,
        pb::UpdateSessionRequest {
            id: session.id.clone(),
            policy_override: Some(no_shell.to_proto()),
            ..Default::default()
        },
    )
    .unwrap();

    let ix_shell_after = store.get_interaction(&ix_shell.id).unwrap();
    assert_eq!(ix_shell_after.state, pb::InteractionState::Resolved as i32);
    let res_sh = ix_shell_after.resolution.unwrap();
    assert_eq!(res_sh.resolved_by.unwrap().channel_id, "system:policy");
    match res_sh.decision {
        Some(pb::interaction_resolution::Decision::ToolApproval(d)) => {
            assert_eq!(d.action, pb::ApprovalAction::Deny as i32);
        }
        other => panic!("expected auto-denied ToolApproval, got {other:?}"),
    }

    // Release the held run cleanly.
    gate.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_permission_regressions_all_deny_no_grant_mixed_unsandboxed_waiter_wakeup_and_update_guard(
) {
    use std::time::Duration;
    use volvoxcode::agent::sandbox::ExecutionPolicy;
    use volvoxcode::core::model::{PACK_BROWSER, PACK_FS_EDIT, PACK_SHELL};

    let tmp = tempfile::tempdir().unwrap();
    let ws_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let store = Store::open(&tmp.path().join("home")).unwrap();
    let gate = volvoxcode::agent::CancelToken::new();
    let gate_clone = gate.clone();
    let factory: BackendFactory = Arc::new(move |_spec: &RunBackendSpec| {
        Ok(Box::new(MockEchoBackend {
            reply: "done".into(),
            ask_user_first: false,
            asked: false,
            emit_thought: false,
            gate: Some(gate_clone.clone()),
        }))
    });
    let core = VolvoxCore::new(store.clone(), factory);
    let _gate_guard = CancelOnDrop(gate.clone());

    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "perm-reg-ws".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(ws_dir.to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let session = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                profile_id: Some("coding".into()),
                title: Some("perm-reg-ses".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();

    // Start an active session run so LivePolicy is registered in orchestrator.
    let send_resp = core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: session.id.clone(),
                idempotency_key: "perm-reg-1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("hold".into())),
                }],
                busy_policy: pb::BusyPolicy::Reject as i32,
                model_override: None,
            },
            "test",
        )
        .unwrap();
    let run_id = send_resp.run_id.unwrap();
    for _ in 0..50 {
        if core.orchestrator.active_policy(&session.id).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(core.orchestrator.active_policy(&session.id).is_some());

    // 1. Regression #8: Remote principal with allow_approvals=false cannot widen auto_approve_* via UpdateSession.
    let no_approval_remote = CallerIdentity::Principal(pb::Principal {
        id: "pr_no_app".into(),
        label: "reader-only".into(),
        kind: pb::PrincipalKind::PairedDevice as i32,
        scopes: Some(pb::PrincipalScopes {
            allow_all_workspaces: true,
            workspace_ids: vec![ws.id.clone()],
            allow_approvals: false,
            allow_admin: false,
        }),
        ..Default::default()
    });
    let mut widened = ExecutionPolicy::default_coding();
    widened.set_pack_auto_approved(PACK_FS_EDIT, true);
    let err = core
        .update_session(
            &no_approval_remote,
            pb::UpdateSessionRequest {
                id: session.id.clone(),
                policy_override: Some(widened.to_proto()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err.code, volvoxcode::domain::ErrorCode::PermissionDenied);

    // 2. Regression #2: Top-level AllowSession with all per_call_actions=Deny must NOT apply any grant.
    let ix_deny_all = store
        .create_interaction(pb::Interaction {
            id: "ix_all_deny_no_grant".into(),
            workspace_id: ws.id.clone(),
            session_id: session.id.clone(),
            run_id: run_id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 1,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![pb::ProposedToolCall {
                        call_id: "c_edit_0".into(),
                        tool_name: "edit_file".into(),
                        args_json: json!({"path": "a.rs"}).to_string(),
                        summary: "edit_file a.rs".into(),
                        escalation_kind: pb::EscalationKind::ToolExecution as i32,
                        target_resource: None,
                        risk_warning: None,
                    }],
                    step: 1,
                    always_allow: Some(pb::AlwaysAllowHint {
                        kind: pb::AlwaysAllowKind::PackSession as i32,
                        targets: vec![PACK_FS_EDIT.into()],
                        label: "edit".into(),
                    }),
                    ..Default::default()
                },
            )),
            resolution: None,
        })
        .unwrap();
    let mut per_call = std::collections::HashMap::new();
    per_call.insert("c_edit_0".to_string(), pb::ApprovalAction::Deny as i32);
    core.respond_interaction(
        &CallerIdentity::LocalOwner,
        pb::RespondInteractionRequest {
            interaction_id: ix_deny_all.id.clone(),
            actor: None,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::AllowSession as i32,
                    grant: Some(pb::PolicyGrant {
                        auto_approve_packs: vec![PACK_FS_EDIT.into()],
                        ..Default::default()
                    }),
                    per_call_actions: per_call,
                    ..Default::default()
                },
            )),
        },
    )
    .unwrap();
    let ses_after = store.get_session(&session.id).unwrap();
    assert!(
        ses_after
            .policy_override
            .as_ref()
            .map(ExecutionPolicy::from_proto)
            .is_none_or(|p| !p.is_pack_auto_approved(PACK_FS_EDIT)),
        "all-Deny per_call_actions must not apply AllowSession grant"
    );

    // 3. Regression #5: Mixed Allow+Deny batch where allowed call is UnsandboxedCommand sets confirm_unsandboxed=true.
    let ix_mixed = store
        .create_interaction(pb::Interaction {
            id: "ix_mixed_unsandboxed".into(),
            workspace_id: ws.id.clone(),
            session_id: session.id.clone(),
            run_id: run_id.clone(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: 2,
            expires_at_ms: None,
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: vec![
                        pb::ProposedToolCall {
                            call_id: "c_unsandboxed".into(),
                            tool_name: "run_shell".into(),
                            args_json: json!({"command": "docker ps", "unsandboxed": true})
                                .to_string(),
                            summary: "run_shell docker ps".into(),
                            escalation_kind: pb::EscalationKind::UnsandboxedCommand as i32,
                            target_resource: None,
                            risk_warning: None,
                        },
                        pb::ProposedToolCall {
                            call_id: "c_browser".into(),
                            tool_name: "web_fetch".into(),
                            args_json: json!({"url": "https://example.com"}).to_string(),
                            summary: "web_fetch".into(),
                            escalation_kind: pb::EscalationKind::ToolExecution as i32,
                            target_resource: None,
                            risk_warning: None,
                        },
                    ],
                    step: 2,
                    ..Default::default()
                },
            )),
            resolution: None,
        })
        .unwrap();

    // Update policy: allow unsandboxed "docker ps" and disable browser pack -> mixed Allow + Deny.
    let mut mixed_pol = ExecutionPolicy::default_coding();
    mixed_pol.sandbox.allow_escalation = true;
    mixed_pol
        .approval
        .shell_rules
        .unsandboxed_allow
        .push("docker ps".into());
    mixed_pol.set_pack(PACK_BROWSER, false);
    core.update_session(
        &CallerIdentity::LocalOwner,
        pb::UpdateSessionRequest {
            id: session.id.clone(),
            policy_override: Some(mixed_pol.to_proto()),
            ..Default::default()
        },
    )
    .unwrap();

    let ix_mixed_after = store.get_interaction(&ix_mixed.id).unwrap();
    assert_eq!(ix_mixed_after.state, pb::InteractionState::Resolved as i32);
    match ix_mixed_after.resolution.unwrap().decision {
        Some(pb::interaction_resolution::Decision::ToolApproval(d)) => {
            assert!(
                d.confirm_unsandboxed,
                "mixed Allow+Deny with allowed UnsandboxedCommand must set confirm_unsandboxed=true"
            );
            assert_eq!(
                d.per_call_actions.get("c_unsandboxed").copied(),
                Some(pb::ApprovalAction::AllowOnce as i32)
            );
            assert_eq!(
                d.per_call_actions.get("c_browser").copied(),
                Some(pb::ApprovalAction::Deny as i32)
            );
        }
        other => panic!("expected mixed ToolApproval decision, got {other:?}"),
    }

    // 4. Regression #10: Real InteractionGate::request_and_wait waiter wakes up via system:policy
    // and session_bus delivers SessionUpdated.
    let mut bus_rx = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            ..Default::default()
        })
        .unwrap();
    let ix_gate = Arc::clone(&core.interactions);
    let cancel = volvoxcode::agent::CancelToken::new();
    let ws_id_c = ws.id.clone();
    let ses_id_c = session.id.clone();
    let run_id_c = run_id.clone();
    let waiter = tokio::spawn(async move {
        ix_gate
            .request_and_wait(
                &ws_id_c,
                &ses_id_c,
                &run_id_c,
                pb::interaction::Prompt::ToolApproval(pb::ToolApprovalPrompt {
                    calls: vec![pb::ProposedToolCall {
                        call_id: "c_wait_edit".into(),
                        tool_name: "edit_file".into(),
                        args_json: json!({"path": "lib.rs"}).to_string(),
                        summary: "edit_file lib.rs".into(),
                        escalation_kind: pb::EscalationKind::ToolExecution as i32,
                        target_resource: None,
                        risk_warning: None,
                    }],
                    step: 3,
                    ..Default::default()
                }),
                &cancel,
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    let mut relax = ExecutionPolicy::default_coding();
    relax.set_pack_auto_approved(PACK_FS_EDIT, true);
    relax.set_pack(PACK_SHELL, true);
    core.update_session(
        &CallerIdentity::LocalOwner,
        pb::UpdateSessionRequest {
            id: session.id.clone(),
            policy_override: Some(relax.to_proto()),
            ..Default::default()
        },
    )
    .unwrap();

    let resolved_ix = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .expect("waiter must wake up on live policy relaxation")
        .unwrap()
        .unwrap();
    assert_eq!(
        resolved_ix
            .resolution
            .as_ref()
            .and_then(|r| r.resolved_by.as_ref())
            .map(|o| o.channel_id.as_str()),
        Some("system:policy")
    );

    let saw_session_updated =
        wait_for_session_updated_auto_approved(&mut bus_rx, PACK_FS_EDIT).await;
    assert!(
        saw_session_updated,
        "session_bus must broadcast SessionUpdated with updated policy"
    );

    // 5. Regression: AllowWorkspace on a session with `policy_override == None`
    // must still update workspace, LivePolicy, broadcast SessionUpdated, and re-evaluate pending approvals.
    let ws2_dir = tmp.path().join("repo2");
    std::fs::create_dir_all(&ws2_dir).unwrap();
    let ws2 = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "allow-ws-inherit".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(ws2_dir.to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();
    let ses2 = core
        .create_session(
            &CallerIdentity::LocalOwner,
            pb::CreateSessionRequest {
                workspace_id: ws2.id.clone(),
                profile_id: Some("coding".into()),
                title: Some("inherit-ses".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: None,
                temporary: false,
            },
        )
        .unwrap();
    assert!(ses2.policy_override.is_none());
    let send2 = core
        .orchestrator
        .send_input(
            pb::SendInputRequest {
                session_id: ses2.id.clone(),
                idempotency_key: "allow-ws-1".into(),
                origin: None,
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text("hold2".into())),
                }],
                busy_policy: pb::BusyPolicy::Reject as i32,
                model_override: None,
            },
            "test",
        )
        .unwrap();
    let run2 = send2.run_id.unwrap();
    for _ in 0..50 {
        if core.orchestrator.active_policy(&ses2.id).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut bus2_rx = core
        .session_bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: ses2.id.clone(),
            ..Default::default()
        })
        .unwrap();

    let mk_edit_ix = |id: &str| {
        store
            .create_interaction(pb::Interaction {
                id: id.into(),
                workspace_id: ws2.id.clone(),
                session_id: ses2.id.clone(),
                run_id: run2.clone(),
                state: pb::InteractionState::Pending as i32,
                created_at_ms: 20,
                expires_at_ms: None,
                prompt: Some(pb::interaction::Prompt::ToolApproval(
                    pb::ToolApprovalPrompt {
                        calls: vec![pb::ProposedToolCall {
                            call_id: format!("c_{id}"),
                            tool_name: "edit_file".into(),
                            args_json: json!({"path": "a.rs"}).to_string(),
                            summary: "edit_file a.rs".into(),
                            escalation_kind: pb::EscalationKind::ToolExecution as i32,
                            target_resource: None,
                            risk_warning: None,
                        }],
                        step: 1,
                        always_allow: Some(pb::AlwaysAllowHint {
                            kind: pb::AlwaysAllowKind::PackSession as i32,
                            targets: vec![PACK_FS_EDIT.into()],
                            label: "edit".into(),
                        }),
                        ..Default::default()
                    },
                )),
                resolution: None,
            })
            .unwrap()
    };
    let ix_ws1 = mk_edit_ix("ix_ws_allow_1");
    let ix_ws2 = mk_edit_ix("ix_ws_allow_2");

    core.respond_interaction(
        &CallerIdentity::LocalOwner,
        pb::RespondInteractionRequest {
            interaction_id: ix_ws1.id.clone(),
            actor: None,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::AllowWorkspace as i32,
                    grant: None,
                    ..Default::default()
                },
            )),
        },
    )
    .unwrap();

    // Workspace policy updated
    let ws2_after = store.get_workspace(&ws2.id).unwrap();
    assert!(
        ExecutionPolicy::from_proto(ws2_after.policy_override.as_ref().unwrap())
            .is_pack_auto_approved(PACK_FS_EDIT)
    );
    // LivePolicy updated
    let live2 = core.orchestrator.active_policy(&ses2.id).unwrap();
    assert!(live2.root_snapshot().is_pack_auto_approved(PACK_FS_EDIT));
    // Pending sibling interaction auto-approved by system:policy
    let ix_ws2_after = store.get_interaction(&ix_ws2.id).unwrap();
    assert_eq!(ix_ws2_after.state, pb::InteractionState::Resolved as i32);
    assert_eq!(
        ix_ws2_after
            .resolution
            .as_ref()
            .and_then(|r| r.resolved_by.as_ref())
            .map(|o| o.channel_id.as_str()),
        Some("system:policy")
    );
    // SessionUpdated broadcast delivered
    let saw_ses2_updated = wait_for_session_updated_auto_approved(&mut bus2_rx, PACK_FS_EDIT).await;
    assert!(
        saw_ses2_updated,
        "session_bus must broadcast SessionUpdated after AllowWorkspace"
    );

    gate.cancel();
}
