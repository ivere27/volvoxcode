//! PTY fixture with its TUI and isolated gRPC server in one process. No Chrome or tools.
use pb::{
    account_service_server::AccountService, artifact_service_server::ArtifactService,
    model_service_server::ModelService, session_service_server::SessionService,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::broadcast;
use tonic::{Request, Response, Status};
use volvoxcode::{
    agent::CancelToken,
    cli::{Client, PromptOptions},
    domain::*,
    rpc::{codec, host::Host, pb, server::GrpcApi},
    service::{Backend, Emit, Service},
    store::Store,
};

type Reply<T> = std::result::Result<Response<T>, Status>;

struct NoBrowser;
impl Backend for NoBrowser {
    fn provider_info(&self, provider_id: &str) -> Option<volvoxcode::provider::ProviderInfo> {
        volvoxcode::provider::ProviderRegistry::with_builtins()
            .resolve(provider_id)
            .ok()
            .map(|p| p.info())
    }
    fn list_providers(&self) -> Vec<volvoxcode::provider::ProviderInfo> {
        volvoxcode::provider::ProviderRegistry::with_builtins().list()
    }
    fn generate(
        &self,
        _: &Account,
        _: &mut Session,
        _: &TurnRequest,
        _: CancelToken,
        _: Emit<'_>,
    ) -> Result<TurnResult> {
        panic!("fixture must not generate")
    }
    fn close(&self, _: &Account, _: &Session) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct FixtureSession {
    session: pb::Session,
    items: Vec<pb::TimelineItem>,
}

struct State {
    observations: Value,
    sessions: BTreeMap<String, FixtureSession>,
    saved_agents: Vec<Value>,
    catalog: pb::ModelCatalog,
    browser_headless: Option<bool>,
    events: broadcast::Sender<pb::SessionEvent>,
}

#[derive(Clone)]
struct Fixture {
    api: GrpcApi,
    host: Arc<Host>,
    state: Arc<Mutex<State>>,
    observations_path: PathBuf,
}

impl Fixture {
    fn save(&self, state: &State) {
        let temp = self.observations_path.with_extension("tmp");
        let mut observations = state.observations.clone();
        observations["saved_agents"] = json!(state.saved_agents);
        observations["saved_sessions"] = json!(state.sessions);
        std::fs::write(&temp, serde_json::to_vec(&observations).unwrap()).unwrap();
        std::fs::rename(temp, &self.observations_path).unwrap();
    }

    fn account_session_reply(
        &self,
        account_id: String,
        headless: Option<bool>,
    ) -> pb::AccountSessionStatus {
        let login = self
            .host
            .service
            .store
            .get::<Value>("local", "account_login", &account_id)
            .ok()
            .and_then(|value| serde_json::from_value(value).ok());
        pb::AccountSessionStatus {
            account_id,
            provider_id: default_provider(),
            active_in_browser: true,
            connected: true,
            endpoint: "http://127.0.0.1:9222".into(),
            browser: Some("Chrome/fixture".into()),
            user_data_dir: "fixture/profile".into(),
            profile_directory: None,
            profile_matches: Some(true),
            view_mode: codec::account_view_mode_from_headless(headless),
            last_verified_sign_in: Some(true),
            checked_at: Some(1),
            login,
            ..Default::default()
        }
    }

    fn cache_models(&self, state: &mut State) {
        state.observations["model_probes"] =
            json!(state.observations["model_probes"].as_u64().unwrap() + 1);
        self.host
            .service
            .store
            .put(
                "default",
                "catalog",
                "models",
                &codec::catalog_from(state.catalog.clone()),
            )
            .unwrap();
        self.save(state);
    }
}

#[tonic::async_trait]
impl AccountService for Fixture {
    async fn upsert_account(&self, _: Request<pb::UpsertAccountRequest>) -> Reply<pb::Account> {
        Err(Status::unimplemented("fixture"))
    }
    async fn delete_account(&self, _: Request<pb::AccountRef>) -> Reply<pb::Empty> {
        Err(Status::unimplemented("fixture"))
    }
    async fn clear_web_history(
        &self,
        r: Request<pb::AccountRef>,
    ) -> Reply<pb::WebHistoryCleanupStatus> {
        self.api.authorize(r.metadata())?;
        let account_id = r.into_inner().account_id;
        if self
            .observations_path
            .parent()
            .unwrap()
            .join("reject-clear-history")
            .exists()
        {
            return Err(Status::failed_precondition(
                "fixture history cleanup failed",
            ));
        }
        let mut state = self.state.lock().unwrap();
        state.observations["history_clear_requests"]
            .as_array_mut()
            .unwrap()
            .push(json!(&account_id));
        let value = pb::WebHistoryCleanupStatus {
            account_id,
            state: "pending".into(),
            started_at: now_ms(),
            updated_at: now_ms(),
            ..Default::default()
        };
        state.observations["history_cleanup"] = json!(&value);
        self.save(&state);
        Ok(Response::new(value))
    }
    async fn get_web_history_cleanup(
        &self,
        r: Request<pb::AccountRef>,
    ) -> Reply<pb::WebHistoryCleanupStatus> {
        self.api.authorize(r.metadata())?;
        let account_id = r.into_inner().account_id;
        let mut state = self.state.lock().unwrap();
        let mut value: pb::WebHistoryCleanupStatus = serde_json::from_value(
            state.observations["history_cleanup"].clone(),
        )
        .unwrap_or_else(|_| pb::WebHistoryCleanupStatus {
            account_id,
            state: "idle".into(),
            ..Default::default()
        });
        match value.state.as_str() {
            "pending" => {
                value.state = "running".into();
                value.deleted = 1;
            }
            "running" => {
                value.state = "completed".into();
                value.deleted = 2;
            }
            _ => {}
        }
        value.updated_at = now_ms();
        state.observations["history_cleanup"] = json!(&value);
        self.save(&state);
        Ok(Response::new(value))
    }
    async fn get_account_usage(&self, r: Request<pb::AccountRef>) -> Reply<pb::AccountUsage> {
        self.api.authorize(r.metadata())?;
        let account_id = r.into_inner().account_id;
        let mut state = self.state.lock().unwrap();
        state.observations["web_usage_queries"] = json!(
            state.observations["web_usage_queries"]
                .as_u64()
                .unwrap_or(0)
                + 1
        );
        self.save(&state);
        Ok(Response::new(pb::AccountUsage {
            account_id: account_id.clone(),
            provider_id: default_provider(),
            server_id: self.host.server_id.clone(),
            quota: Some(pb::account_usage::Quota::Web(pb::WebUsage {
                account_id,
                checked_at: now_ms(),
                plan: Some("Fixture plan".into()),
                timezone: "Asia/Seoul".into(),
                updated_label: "Updated just now".into(),
                limits: vec![
                    pb::WebUsageLimit {
                        label: "Current usage".into(),
                        used: Some("25% used".into()),
                        used_percent: Some(25.0),
                        reset: Some("Resets at 5:41 AM".into()),
                        ..Default::default()
                    },
                    pb::WebUsageLimit {
                        label: "Weekly limit".into(),
                        used: Some("0% used".into()),
                        used_percent: Some(0.0),
                        reset: Some("Resets Nov 20 at 3:41 PM".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })),
            ..Default::default()
        }))
    }
    async fn list_accounts(&self, r: Request<pb::Empty>) -> Reply<pb::AccountList> {
        self.api.list_accounts(r).await
    }
    async fn ensure_provider_account(&self, r: Request<pb::ProviderRef>) -> Reply<pb::Account> {
        self.api.ensure_provider_account(r).await
    }
    async fn set_active_account(&self, r: Request<pb::AccountRef>) -> Reply<pb::Account> {
        self.api.set_active_account(r).await
    }
    async fn attach_browser(
        &self,
        _: Request<pb::AttachBrowserRequest>,
    ) -> Reply<pb::AccountSessionStatus> {
        Err(Status::unimplemented("fixture"))
    }
    async fn detach_browser(&self, _: Request<pb::AccountRef>) -> Reply<pb::AccountSessionStatus> {
        Err(Status::unimplemented("fixture"))
    }
    async fn open_login(&self, r: Request<pb::AccountRef>) -> Reply<pb::Empty> {
        self.api.authorize(r.metadata())?;
        let account_id = r.into_inner().account_id;
        let account_id = if account_id.is_empty() {
            "default".into()
        } else {
            account_id
        };
        let store = &self.host.service.store;
        let mut account: Account = store.get("local", "account", &account_id).unwrap();
        account.state = "awaiting_human".into();
        store
            .put("local", "account", &account_id, &account)
            .unwrap();
        store
            .put(
                "local",
                "account_login",
                &account_id,
                &json!({"state":"waiting","error":""}),
            )
            .unwrap();
        let fixture = self.clone();
        tokio::spawn(async move {
            let completed = fixture
                .observations_path
                .parent()
                .unwrap()
                .join("login-complete");
            for _ in 0..800 {
                if completed.exists() {
                    let store = &fixture.host.service.store;
                    fixture.cache_models(&mut fixture.state.lock().unwrap());
                    account.state = "ready".into();
                    store
                        .put("local", "account", &account_id, &account)
                        .unwrap();
                    store
                        .put(
                            "local",
                            "account_login",
                            &account_id,
                            &json!({"state":"ready","error":""}),
                        )
                        .unwrap();
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        });
        Ok(Response::new(pb::Empty {}))
    }
    async fn pause_account(&self, r: Request<pb::AccountRef>) -> Reply<pb::Account> {
        self.api.pause_account(r).await
    }
    async fn set_account_view(
        &self,
        r: Request<pb::SetAccountViewRequest>,
    ) -> Reply<pb::AccountSessionStatus> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let headless = codec::account_view_mode_to_headless(req.mode)
            .map_err(|e| Status::invalid_argument(e.message))?;
        let mode_str = if headless { "hidden" } else { "visible" };
        let mut state = self.state.lock().unwrap();
        state.browser_headless = Some(headless);
        state.observations["account_view_requests"]
            .as_array_mut()
            .unwrap()
            .push(json!({"account_id": req.account_id, "mode": mode_str}));
        self.save(&state);
        Ok(Response::new(self.account_session_reply(
            req.account_id,
            state.browser_headless,
        )))
    }
    async fn get_account_session(
        &self,
        r: Request<pb::AccountRef>,
    ) -> Reply<pb::AccountSessionStatus> {
        self.api.authorize(r.metadata())?;
        let headless = self.state.lock().unwrap().browser_headless;
        Ok(Response::new(self.account_session_reply(
            r.into_inner().account_id,
            headless,
        )))
    }
}

#[tonic::async_trait]
impl ModelService for Fixture {
    async fn get_catalog(&self, r: Request<pb::AccountRef>) -> Reply<pb::ModelCatalog> {
        self.api.get_catalog(r).await
    }
    async fn refresh_catalog(&self, r: Request<pb::AccountRef>) -> Reply<pb::ModelCatalog> {
        self.api.authorize(r.metadata())?;
        let mut state = self.state.lock().unwrap();
        self.cache_models(&mut state);
        Ok(Response::new(state.catalog.clone()))
    }
}

#[tonic::async_trait]
impl ArtifactService for Fixture {
    type GetArtifactStream = volvoxcode::rpc::server::TypedStream<pb::GetArtifactChunk>;

    async fn put_artifact(
        &self,
        r: Request<tonic::Streaming<pb::PutArtifactChunk>>,
    ) -> Reply<pb::ArtifactMeta> {
        let response = self.api.put_artifact(r).await?;
        let artifact = response.get_ref();
        let (_, bytes) = self
            .host
            .service
            .store
            .artifact_bytes(&artifact.scope, &artifact.id)
            .map_err(codec::status)?;
        let content = String::from_utf8_lossy(&bytes).into_owned();
        let mut state = self.state.lock().unwrap();
        state.observations["uploads"]
            .as_array_mut()
            .unwrap()
            .push(json!(content));
        state.observations["uploaded_ids"]
            .as_array_mut()
            .unwrap()
            .push(json!(artifact.id));
        self.save(&state);
        Ok(response)
    }
    async fn get_artifact(&self, r: Request<pb::ArtifactRef>) -> Reply<Self::GetArtifactStream> {
        self.api.get_artifact(r).await
    }
    async fn get_artifact_meta(&self, r: Request<pb::ArtifactRef>) -> Reply<pb::ArtifactMeta> {
        self.api.get_artifact_meta(r).await
    }
}

#[tonic::async_trait]
impl SessionService for Fixture {
    type SubscribeSessionStream = volvoxcode::rpc::server::TypedStream<pb::SessionEvent>;

    async fn hold_sessions(
        &self,
        r: Request<tonic::Streaming<pb::SessionLeaseUpdate>>,
    ) -> Reply<pb::Empty> {
        self.api.authorize(r.metadata())?;
        let mut stream = r.into_inner();
        while let Ok(Some(_)) = stream.message().await {}
        Ok(Response::new(pb::Empty {}))
    }

    async fn create_session(&self, r: Request<pb::CreateSessionRequest>) -> Reply<pb::Session> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let mut state = self.state.lock().unwrap();
        let n = state.observations["tasks"].as_array().map_or(0, Vec::len) + 1;
        let id = if n == 1 {
            "conv_fixture".to_owned()
        } else {
            format!("conv_fixture_{n}")
        };
        let now = now_ms();
        let session = pb::Session {
            id: id.clone(),
            workspace_id: req.workspace_id,
            title: req.title.unwrap_or_default(),
            status: pb::SessionStatus::Idle as i32,
            isolation: if req.isolation == pb::SessionIsolation::Unspecified as i32 {
                pb::SessionIsolation::SharedDir as i32
            } else {
                req.isolation
            },
            profile_id: req.profile_id.unwrap_or_else(|| "coding".into()),
            model: req.model,
            policy_override: req.policy_override,
            active_run_id: None,
            worktree_path: None,
            worktree_branch: None,
            last_seq: 0,
            pending_interactions: 0,
            created_at_ms: now,
            updated_at_ms: now,
            temporary: req.temporary,
        };
        state.sessions.insert(
            id,
            FixtureSession {
                session: session.clone(),
                items: Vec::new(),
            },
        );
        self.save(&state);
        Ok(Response::new(session))
    }

    async fn get_session(&self, r: Request<pb::SessionRef>) -> Reply<pb::Session> {
        self.api.authorize(r.metadata())?;
        let id = r.into_inner().id;
        self.state
            .lock()
            .unwrap()
            .sessions
            .get(&id)
            .map(|entry| Response::new(entry.session.clone()))
            .ok_or_else(|| Status::not_found("no session"))
    }

    async fn list_sessions(&self, r: Request<pb::ListSessionsRequest>) -> Reply<pb::SessionList> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let limit = if req.limit == 0 {
            50
        } else {
            (req.limit as usize).clamp(1, 500)
        };
        let state = self.state.lock().unwrap();
        let mut sessions: Vec<pb::Session> = state
            .sessions
            .values()
            .map(|entry| entry.session.clone())
            .filter(|s| {
                req.workspace_id
                    .as_deref()
                    .filter(|w| !w.is_empty())
                    .is_none_or(|w| s.workspace_id == w)
            })
            .collect();
        sessions.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                .then_with(|| b.id.cmp(&a.id))
        });
        sessions.truncate(limit);
        Ok(Response::new(pb::SessionList {
            sessions,
            next_cursor: None,
        }))
    }

    async fn update_session(&self, r: Request<pb::UpdateSessionRequest>) -> Reply<pb::Session> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let mut state = self.state.lock().unwrap();
        let Some(entry) = state.sessions.get_mut(&req.id) else {
            return Err(Status::not_found("no session"));
        };
        if let Some(title) = req.title {
            entry.session.title = title;
        }
        if let Some(profile_id) = req.profile_id {
            entry.session.profile_id = profile_id;
        }
        if req.model.is_some() {
            entry.session.model = req.model;
        }
        if req.policy_override.is_some() {
            entry.session.policy_override = req.policy_override;
        }
        entry.session.updated_at_ms = now_ms();
        let updated = entry.session.clone();
        self.save(&state);
        Ok(Response::new(updated))
    }

    async fn fork_session(&self, _: Request<pb::ForkSessionRequest>) -> Reply<pb::Session> {
        Err(Status::unimplemented("fixture"))
    }

    async fn delete_session(&self, r: Request<pb::SessionRef>) -> Reply<pb::Empty> {
        self.api.authorize(r.metadata())?;
        let id = r.into_inner().id;
        if self
            .observations_path
            .parent()
            .unwrap()
            .join("reject-delete")
            .exists()
        {
            return Err(Status::failed_precondition("fixture deletion failed"));
        }
        let mut state = self.state.lock().unwrap();
        if state.sessions.remove(&id).is_none() {
            return Err(Status::not_found("no session"));
        }
        state
            .saved_agents
            .retain(|job| job["conversation_id"].as_str() != Some(id.as_str()));
        state.observations["deleted_ids"]
            .as_array_mut()
            .unwrap()
            .push(json!(id));
        self.save(&state);
        Ok(Response::new(pb::Empty {}))
    }

    async fn send_input(&self, r: Request<pb::SendInputRequest>) -> Reply<pb::SendInputResponse> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let mut state = self.state.lock().unwrap();
        let mut text_parts = Vec::new();
        let mut artifact_ids = Vec::new();
        for part in &req.parts {
            match &part.kind {
                Some(pb::content_part::Kind::Text(t)) => text_parts.push(t.clone()),
                Some(pb::content_part::Kind::Artifact(a)) => {
                    artifact_ids.push(a.artifact_id.clone())
                }
                _ => {}
            }
        }
        let task_text = text_parts.join("\n");
        let n = state.observations["tasks"].as_array().unwrap().len() + 1;
        let run_id = if n == 1 {
            "agent_fixture".to_owned()
        } else {
            format!("agent_fixture_{n}")
        };
        let (session_mode, model, thinking, chat_only, tool_approval) = {
            let entry = state
                .sessions
                .get(&req.session_id)
                .ok_or_else(|| Status::not_found("no session"))?;
            let mode = if entry.session.temporary {
                "temporary"
            } else {
                "chat"
            };
            let sel = req.model_override.as_ref().or(entry.session.model.as_ref());
            let chat_only = entry.session.profile_id == "chat";
            let approval = match entry
                .session
                .policy_override
                .as_ref()
                .and_then(|p| p.approval.as_ref())
                .map(|a| a.mode)
            {
                Some(m) if m == pb::ApprovalMode::BypassAll as i32 => "auto",
                _ => "ask",
            };
            (
                mode.to_owned(),
                sel.and_then(|m| m.model.clone()),
                sel.and_then(|m| m.thinking.clone()),
                chat_only,
                approval,
            )
        };
        state.observations["tasks"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "task": task_text,
                "model": model,
                "thinking": thinking,
                "artifacts": artifact_ids,
                "session_mode": session_mode,
                "chat_only": chat_only,
                "tool_approval": tool_approval,
                "conversation_id": req.session_id,
            }));

        let final_response = format!(
            "Attachment turn {n} completed.\n\n**Important result** with *emphasis* and `file_name.rs`.\n```rust\nlet answer = 42;\n```\n\n| Item | State |\n| :--- | ---: |\n| **\u{754c}\u{8a9e}** | `ready` |\n| test | 42 |"
        );

        let now = now_ms();
        let (user_item, assistant_item) = {
            let entry = state.sessions.get_mut(&req.session_id).unwrap();
            if entry.session.title.is_empty() {
                entry.session.title = task_text.clone();
            }
            entry.session.last_seq += 1;
            let user_seq = entry.session.last_seq;
            let user_item = pb::TimelineItem {
                id: format!("item_u_{n}"),
                session_id: req.session_id.clone(),
                seq: user_seq,
                run_id: Some(run_id.clone()),
                created_at_ms: now,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: req.origin.clone(),
                    parts: req.parts.clone(),
                    steered: false,
                })),
            };
            entry.items.push(user_item.clone());

            entry.session.last_seq += 1;
            let asst_seq = entry.session.last_seq;
            let assistant_item = pb::TimelineItem {
                id: format!("item_a_{n}"),
                session_id: req.session_id.clone(),
                seq: asst_seq,
                run_id: Some(run_id.clone()),
                created_at_ms: now,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text(final_response.clone())),
                        }],
                        model: model.clone(),
                        usage: None,
                        timing: None,
                        files_changed: Vec::new(),
                    },
                )),
            };
            entry.items.push(assistant_item.clone());
            entry.session.status = pb::SessionStatus::Idle as i32;
            entry.session.updated_at_ms = now;
            (user_item, assistant_item)
        };

        state.saved_agents.push(json!({
            "id": run_id,
            "conversation_id": req.session_id,
            "state": "completed",
            "result": {
                "status": "completed",
                "final_response": final_response,
            },
        }));
        let _ = state.events.send(pb::SessionEvent {
            session_id: req.session_id.clone(),
            seq: user_item.seq,
            at_ms: now,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::ItemAdded(user_item.clone())),
        });
        let _ = state.events.send(pb::SessionEvent {
            session_id: req.session_id.clone(),
            seq: assistant_item.seq,
            at_ms: now,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::ItemAdded(
                assistant_item.clone(),
            )),
        });
        let _ = state.events.send(pb::SessionEvent {
            session_id: req.session_id.clone(),
            seq: assistant_item.seq,
            at_ms: now,
            ephemeral: true,
            payload: Some(pb::session_event::Payload::RunChanged(
                pb::RunStatusChanged {
                    run_id: run_id.clone(),
                    state: pb::RunState::Completed as i32,
                    error: None,
                    usage: None,
                    elapsed_ms: 1,
                    finish_reason: None,
                },
            )),
        });
        self.save(&state);
        Ok(Response::new(pb::SendInputResponse {
            item_id: user_item.id,
            seq: user_item.seq,
            disposition: pb::InputDisposition::StartedRun as i32,
            run_id: Some(run_id),
        }))
    }

    async fn cancel_run(&self, _: Request<pb::CancelRunRequest>) -> Reply<pb::Empty> {
        Ok(Response::new(pb::Empty {}))
    }

    async fn list_queued_inputs(&self, _: Request<pb::SessionRef>) -> Reply<pb::QueuedInputList> {
        Ok(Response::new(pb::QueuedInputList::default()))
    }

    async fn cancel_queued_input(
        &self,
        _: Request<pb::CancelQueuedInputRequest>,
    ) -> Reply<pb::Empty> {
        Ok(Response::new(pb::Empty {}))
    }

    async fn get_session_diff(
        &self,
        r: Request<pb::GetSessionDiffRequest>,
    ) -> Reply<pb::SessionDiff> {
        Ok(Response::new(pb::SessionDiff {
            session_id: r.into_inner().session_id,
            branch: None,
            diff: String::new(),
            files_changed: Vec::new(),
            has_changes: false,
            truncated: false,
            diff_artifact_id: None,
        }))
    }

    async fn merge_worktree(
        &self,
        _: Request<pb::MergeWorktreeRequest>,
    ) -> Reply<pb::MergeWorktreeResult> {
        Err(Status::unimplemented("fixture"))
    }

    async fn discard_worktree(&self, _: Request<pb::SessionRef>) -> Reply<pb::Empty> {
        Ok(Response::new(pb::Empty {}))
    }

    async fn get_timeline(&self, r: Request<pb::GetTimelineRequest>) -> Reply<pb::TimelinePage> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let state = self.state.lock().unwrap();
        let Some(entry) = state.sessions.get(&req.session_id) else {
            return Err(Status::not_found("no session"));
        };
        let mut items: Vec<pb::TimelineItem> = entry
            .items
            .iter()
            .filter(|item| req.after_seq.is_none_or(|after| item.seq > after))
            .filter(|item| req.before_seq.is_none_or(|before| item.seq < before))
            .cloned()
            .collect();
        let limit = if req.limit == 0 {
            100
        } else {
            req.limit as usize
        };
        let has_more = items.len() > limit;
        items.truncate(limit);
        Ok(Response::new(pb::TimelinePage { items, has_more }))
    }

    async fn get_timeline_item(&self, r: Request<pb::TimelineItemRef>) -> Reply<pb::TimelineItem> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let state = self.state.lock().unwrap();
        let Some(entry) = state.sessions.get(&req.session_id) else {
            return Err(Status::not_found("no session"));
        };
        entry
            .items
            .iter()
            .find(|item| item.id == req.item_id)
            .cloned()
            .map(Response::new)
            .ok_or_else(|| Status::not_found("no timeline item"))
    }

    async fn subscribe_session(
        &self,
        r: Request<pb::SubscribeSessionRequest>,
    ) -> Reply<Self::SubscribeSessionStream> {
        self.api.authorize(r.metadata())?;
        let req = r.into_inner();
        let backfill_after = match req.start_from {
            Some(pb::subscribe_session_request::StartFrom::AfterSeq(seq)) => Some(seq.max(0)),
            Some(pb::subscribe_session_request::StartFrom::LiveOnly(_)) | None => None,
        };
        let (backfill, mut rx) = {
            let state = self.state.lock().unwrap();
            let backfill: Vec<pb::SessionEvent> = backfill_after
                .and_then(|after| {
                    state.sessions.get(&req.session_id).map(|entry| {
                        entry
                            .items
                            .iter()
                            .filter(|item| item.seq > after)
                            .filter(|item| {
                                req.run_id
                                    .as_deref()
                                    .is_none_or(|rid| item.run_id.as_deref() == Some(rid))
                            })
                            .map(|item| pb::SessionEvent {
                                session_id: req.session_id.clone(),
                                seq: item.seq,
                                at_ms: item.created_at_ms,
                                ephemeral: false,
                                payload: Some(pb::session_event::Payload::ItemAdded(item.clone())),
                            })
                            .collect()
                    })
                })
                .unwrap_or_default();
            (backfill, state.events.subscribe())
        };
        let session_id = req.session_id;
        let (tx, stream_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            for ev in backfill {
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            while let Ok(ev) = rx.recv().await {
                if ev.session_id == session_id && tx.send(Ok(ev)).await.is_err() {
                    break;
                }
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(stream_rx),
        )))
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = PathBuf::from(
        args.first()
            .expect("usage: tui_fixture STATE_DIR [TUI options]"),
    );
    if std::env::var_os("VOLVOXCODE_HOME").is_none() {
        std::env::set_var("VOLVOXCODE_HOME", root.parent().unwrap_or(&root));
    }
    let options = PromptOptions::parse(&args[1..]).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (host, endpoint, server) = runtime.block_on(start(root));
    let client = Client::at(&endpoint, FIXTURE_TOKEN).unwrap();
    let result = volvoxcode::tui::run_with_client(options, client);
    host.shutdown();
    server.abort();
    let _ = runtime.block_on(server);
    drop(host);
    drop(runtime);
    result.unwrap();
}

const FIXTURE_TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn start(root: PathBuf) -> (Arc<Host>, String, tokio::task::JoinHandle<()>) {
    let store = Store::open(&root).unwrap();
    store
        .put(
            "local",
            "account",
            "default",
            &Account {
                id: "default".into(),
                provider: default_provider(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: Some(AccountBrowser {
                    port: volvoxcode::browser_host::DEFAULT_CDP_PORT,
                    user_data_dir: root.join("profile"),
                    profile_directory: None,
                    managed: true,
                    driver: volvoxcode::domain::BrowserDriverMode::Cdp,
                }),
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
        )
        .unwrap();
    store.set_active_account_id("default").unwrap();
    let host = Host::workspace_with_service(
        Service::new(store, Arc::new(NoBrowser)).unwrap(),
        None,
        None,
        None,
    )
    .unwrap();
    let models = json!([
        {"mode_id":"flash","label":"3.5 Flash-Lite","sublabel":"Quick answers"},
        {"mode_id":"hydrogen","label":"4.0 Hydrogen","sublabel":"Everyday help","selected":true},
        {"mode_id":"argon","label":"4.0 Argon","sublabel":"Code & analysis"}
    ]);
    let levels: Vec<Value> = ["Low", "Medium", "High", "Ultra"]
        .iter()
        .enumerate()
        .map(|(i, l)| json!({"level":format!("option:{i}"),"label":l,"selected":i==0}))
        .collect();
    let catalog_record: ModelCatalogRecord = serde_json::from_value(json!({
        "models": models,
        "thinking": levels,
        "model_thinking": {"flash": [], "hydrogen": levels, "argon": levels}
    }))
    .unwrap();
    let catalog = codec::catalog_to("default", &host.server_id, catalog_record);
    let mut observations: Value = std::fs::read(root.join("observations.json"))
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
        .unwrap_or_else(|| json!({"uploads":[],"uploaded_ids":[],"tasks":[],"model_probes":0}));
    if !observations["deleted_ids"].is_array() {
        observations["deleted_ids"] = json!([]);
    }
    if !observations["history_clear_requests"].is_array() {
        observations["history_clear_requests"] = json!([]);
    }
    if !observations["account_view_requests"].is_array() {
        observations["account_view_requests"] = json!([]);
    }
    let sessions: BTreeMap<String, FixtureSession> =
        serde_json::from_value(observations["saved_sessions"].clone()).unwrap_or_default();
    let saved_agents: Vec<Value> =
        serde_json::from_value(observations["saved_agents"].clone()).unwrap_or_default();
    let (events, _) = broadcast::channel(128);
    let fixture = Fixture {
        api: GrpcApi::new(host.clone(), Some(FIXTURE_TOKEN.into())),
        host: host.clone(),
        state: Arc::new(Mutex::new(State {
            observations,
            sessions,
            saved_agents,
            catalog,
            browser_headless: Some(true),
            events,
        })),
        observations_path: root.join("observations.json"),
    };
    fixture.save(&fixture.state.lock().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(pb::platform_service_server::PlatformServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::workspace_service_server::WorkspaceServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(
                pb::interaction_service_server::InteractionServiceServer::new(fixture.api.clone()),
            )
            .add_service(pb::channel_service_server::ChannelServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::trigger_service_server::TriggerServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::provider_service_server::ProviderServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::completion_service_server::CompletionServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::event_service_server::EventServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::browser_service_server::BrowserServiceServer::new(
                fixture.api.clone(),
            ))
            .add_service(pb::account_service_server::AccountServiceServer::new(
                fixture.clone(),
            ))
            .add_service(pb::model_service_server::ModelServiceServer::new(
                fixture.clone(),
            ))
            .add_service(pb::artifact_service_server::ArtifactServiceServer::new(
                fixture.clone(),
            ))
            .add_service(pb::session_service_server::SessionServiceServer::new(
                fixture,
            ))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (host, endpoint, server)
}
