//! Telegram Bot Adapter (Long Polling, SWITCHABLE_INBOX & Forum Topics, Inline Keyboards).
use crate::{
    agent::CancelToken,
    channels::{
        coalescer::{
            format_interaction_prompt, is_actor_allowed, parse_interaction_callback,
            split_markdown_chunks, TELEGRAM_MAX_CHARS,
        },
        http_json,
    },
    domain::{Result, ServiceError},
    rpc::{client::RpcClient, pb},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramConfig {
    pub bot_token: String,
    #[serde(default = "default_telegram_api_base")]
    pub api_base: String,
    #[serde(default = "default_telegram_channel_id")]
    pub channel_id: String,
    #[serde(default = "default_workspace_id")]
    pub default_workspace_id: String,
    #[serde(default)]
    pub allowed_actor_ids: Vec<String>,
    #[serde(default)]
    pub allow_approvals: bool,
}

fn default_telegram_api_base() -> String {
    "https://api.telegram.org".into()
}
fn default_telegram_channel_id() -> String {
    "telegram:default".into()
}
fn default_workspace_id() -> String {
    crate::core::model::PERSONAL_WORKSPACE_ID.into()
}

pub struct TelegramAdapter {
    cfg: TelegramConfig,
    rpc: RpcClient,
    active_watchers: Arc<Mutex<HashSet<String>>>,
}

impl TelegramAdapter {
    pub fn new(cfg: TelegramConfig, rpc: RpcClient) -> Self {
        Self {
            cfg,
            rpc,
            active_watchers: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn api_url(&self, method: &str) -> String {
        format!(
            "{}/bot{}/{}",
            self.cfg.api_base.trim_end_matches('/'),
            self.cfg.bot_token,
            method
        )
    }

    async fn send_message(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
        buttons: &[(String, String)],
    ) -> Result<()> {
        let chunks = split_markdown_chunks(text, TELEGRAM_MAX_CHARS);
        let last_idx = chunks.len().saturating_sub(1);
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut body = json!({
                "chat_id": chat_id,
                "text": chunk,
            });
            if let Some(tid) = thread_id.and_then(|s| s.parse::<i64>().ok()) {
                body["message_thread_id"] = json!(tid);
            }
            if idx == last_idx && !buttons.is_empty() {
                let row: Vec<Value> = buttons
                    .iter()
                    .map(|(data, label)| json!({ "text": label, "callback_data": data }))
                    .collect();
                body["reply_markup"] = json!({ "inline_keyboard": [row] });
            }
            let _ = http_json("POST", &self.api_url("sendMessage"), None, Some(body)).await?;
        }
        Ok(())
    }

    /// Registers the channel, resumes delivery for existing bindings, and runs Long Polling.
    pub async fn run(self: Arc<Self>, cancel: CancelToken) -> Result<()> {
        self.rpc
            .channel()
            .register_channel(pb::RegisterChannelRequest {
                id: self.cfg.channel_id.clone(),
                kind: pb::ChannelKind::Telegram as i32,
                display_name: "Telegram Bot".into(),
                capabilities: Some(pb::ChannelCapabilities {
                    streaming_deltas: false,
                    message_edit: true,
                    interactive_buttons: true,
                    threads: true,
                    media_upload: true,
                    max_message_chars: TELEGRAM_MAX_CHARS as u32,
                }),
            })
            .await?;

        // Resume watchers for all existing bindings of this channel (no lost messages across restarts!)
        if let Ok(list) = self
            .rpc
            .channel()
            .list_bindings(pb::ListBindingsRequest {
                channel_id: Some(self.cfg.channel_id.clone()),
                workspace_id: None,
                session_id: None,
            })
            .await
        {
            for binding in list.bindings {
                self.ensure_binding_watcher(binding, cancel.clone()).await;
            }
        }

        let mut offset: i64 = 0;
        while !cancel.is_cancelled() {
            let url = format!("{}?offset={offset}&timeout=20", self.api_url("getUpdates"));
            let resp = tokio::select! {
                _ = cancel.cancelled() => break,
                r = http_json("GET", &url, None, None) => r,
            };
            let Ok(val) = resp else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let Some(updates) = val.get("result").and_then(Value::as_array) else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            for update in updates {
                if let Some(uid) = update.get("update_id").and_then(Value::as_i64) {
                    offset = offset.max(uid + 1);
                }
                let _ = self.handle_update(update, cancel.clone()).await;
            }
        }
        Ok(())
    }

    pub async fn handle_update(&self, update: &Value, cancel: CancelToken) -> Result<()> {
        if let Some(cb) = update.get("callback_query") {
            return self.handle_callback_query(cb).await;
        }
        let Some(msg) = update.get("message") else {
            return Ok(());
        };
        let Some(chat_id) = msg
            .get("chat")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
        else {
            return Ok(());
        };
        let thread_id = msg
            .get("message_thread_id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string());
        let actor_id = msg
            .get("from")
            .and_then(|u| u.get("id"))
            .and_then(Value::as_i64)
            .map(|id| format!("tg:{id}"))
            .unwrap_or_default();
        let actor_name = msg
            .get("from")
            .and_then(|u| u.get("first_name"))
            .and_then(Value::as_str)
            .unwrap_or("Telegram User")
            .to_string();
        let text = msg.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            return Ok(());
        }
        let ext_msg_id = msg
            .get("message_id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string());

        // Lookup or create binding
        let binding = self
            .resolve_or_create_binding(&chat_id, thread_id.as_deref())
            .await?;

        // Default-deny whitelist check!
        if !is_actor_allowed(&binding, &actor_id) {
            return Ok(());
        }

        // Handle slash commands (/new, /ws, /cancel)
        if text == "/new" {
            let ses = self
                .rpc
                .session()
                .create_session(pb::CreateSessionRequest {
                    workspace_id: binding.workspace_id.clone(),
                    title: None,
                    profile_id: None,
                    model: None,
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                })
                .await?;
            let updated = self
                .rpc
                .channel()
                .upsert_binding(pb::UpsertBindingRequest {
                    id: Some(binding.id.clone()),
                    channel_id: binding.channel_id.clone(),
                    external_chat_id: binding.external_chat_id.clone(),
                    external_thread_id: binding.external_thread_id.clone(),
                    routing_policy: binding.routing_policy,
                    workspace_id: binding.workspace_id.clone(),
                    session_id: Some(ses.id.clone()),
                    allowed_actor_ids: binding.allowed_actor_ids.clone(),
                    allow_approvals: binding.allow_approvals,
                })
                .await?;
            self.ensure_binding_watcher(updated, cancel).await;
            let _ = self
                .send_message(
                    &chat_id,
                    thread_id.as_deref(),
                    &format!("Started new session: {}", ses.id),
                    &[],
                )
                .await;
            return Ok(());
        }
        if text == "/cancel" {
            if let Some(sid) = &binding.session_id {
                let _ = self
                    .rpc
                    .session()
                    .cancel_run(pb::CancelRunRequest {
                        session_id: sid.clone(),
                        run_id: None,
                    })
                    .await;
                let _ = self
                    .send_message(&chat_id, thread_id.as_deref(), "Cancelled active run.", &[])
                    .await;
            }
            return Ok(());
        }

        let session_id = match binding.session_id.clone() {
            Some(sid) if !sid.is_empty() => sid,
            _ => {
                let ses = self
                    .rpc
                    .session()
                    .create_session(pb::CreateSessionRequest {
                        workspace_id: binding.workspace_id.clone(),
                        title: None,
                        profile_id: None,
                        model: None,
                        isolation: pb::SessionIsolation::SharedDir as i32,
                        policy_override: None,
                        temporary: false,
                    })
                    .await?;
                let updated = self
                    .rpc
                    .channel()
                    .upsert_binding(pb::UpsertBindingRequest {
                        id: Some(binding.id.clone()),
                        channel_id: binding.channel_id.clone(),
                        external_chat_id: binding.external_chat_id.clone(),
                        external_thread_id: binding.external_thread_id.clone(),
                        routing_policy: binding.routing_policy,
                        workspace_id: binding.workspace_id.clone(),
                        session_id: Some(ses.id.clone()),
                        allowed_actor_ids: binding.allowed_actor_ids.clone(),
                        allow_approvals: binding.allow_approvals,
                    })
                    .await?;
                self.ensure_binding_watcher(updated, cancel.clone()).await;
                ses.id
            }
        };

        self.ensure_binding_watcher(binding.clone(), cancel).await;

        let idem = format!("tg:{}:{}", chat_id, ext_msg_id.as_deref().unwrap_or("0"));
        self.rpc
            .session()
            .send_input(pb::SendInputRequest {
                session_id,
                idempotency_key: idem,
                origin: Some(pb::InputOrigin {
                    channel_id: self.cfg.channel_id.clone(),
                    actor_id,
                    actor_name,
                    external_message_id: ext_msg_id,
                }),
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text(text.to_string())),
                }],
                busy_policy: pb::BusyPolicy::Steer as i32,
                model_override: None,
            })
            .await?;
        Ok(())
    }

    async fn handle_callback_query(&self, cb: &Value) -> Result<()> {
        let cb_id = cb.get("id").and_then(Value::as_str).unwrap_or("");
        let data = cb.get("data").and_then(Value::as_str).unwrap_or("");
        let actor_id = cb
            .get("from")
            .and_then(|u| u.get("id"))
            .and_then(Value::as_i64)
            .map(|id| format!("tg:{id}"))
            .unwrap_or_default();
        let actor_name = cb
            .get("from")
            .and_then(|u| u.get("first_name"))
            .and_then(Value::as_str)
            .unwrap_or("Telegram User")
            .to_string();
        let chat_id = cb
            .get("message")
            .and_then(|m| m.get("chat"))
            .and_then(|c| c.get("id"))
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();

        // Check binding allow_approvals, actor whitelist, AND target interaction ownership.
        let bindings = self
            .rpc
            .channel()
            .list_bindings(pb::ListBindingsRequest {
                channel_id: Some(self.cfg.channel_id.clone()),
                workspace_id: None,
                session_id: None,
            })
            .await?;
        let matching_bindings: Vec<&pb::ChannelBinding> = bindings
            .bindings
            .iter()
            .filter(|b| {
                b.external_chat_id == chat_id && b.allow_approvals && is_actor_allowed(b, &actor_id)
            })
            .collect();
        if matching_bindings.is_empty() {
            let _ = http_json(
                "POST",
                &self.api_url("answerCallbackQuery"),
                None,
                Some(json!({ "callback_query_id": cb_id, "text": "Not authorized" })),
            )
            .await;
            return Ok(());
        }

        let actor = pb::InputOrigin {
            channel_id: self.cfg.channel_id.clone(),
            actor_id,
            actor_name,
            external_message_id: Some(cb_id.to_string()),
        };
        if let Some(req) = parse_interaction_callback(data, actor) {
            let pending = self
                .rpc
                .interaction()
                .list_pending(pb::ListPendingRequest {
                    workspace_id: None,
                    session_id: None,
                })
                .await?;
            let reply_text = if let Some(target_ix) = pending
                .interactions
                .iter()
                .find(|ix| ix.id == req.interaction_id)
            {
                let owns_interaction = matching_bindings.iter().any(|b| {
                    b.workspace_id == target_ix.workspace_id
                        && (b.session_id.is_none()
                            || b.session_id.as_deref() == Some(target_ix.session_id.as_str())
                            || b.routing_policy
                                == pb::RoutingPolicy::WorkspaceThreadPerSession as i32)
                });
                if !owns_interaction {
                    "Not authorized for this session"
                } else {
                    match self.rpc.interaction().respond(req).await {
                        Ok(_) => "Recorded!",
                        Err(e) if e.code == crate::domain::ErrorCode::Conflict => {
                            "Already resolved on another channel"
                        }
                        Err(_) => "Failed to resolve",
                    }
                }
            } else {
                "Already resolved or expired"
            };
            let _ = http_json(
                "POST",
                &self.api_url("answerCallbackQuery"),
                None,
                Some(json!({ "callback_query_id": cb_id, "text": reply_text })),
            )
            .await;
        }
        Ok(())
    }

    async fn resolve_or_create_binding(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
    ) -> Result<pb::ChannelBinding> {
        let list = self
            .rpc
            .channel()
            .list_bindings(pb::ListBindingsRequest {
                channel_id: Some(self.cfg.channel_id.clone()),
                workspace_id: None,
                session_id: None,
            })
            .await?;
        if let Some(existing) = list
            .bindings
            .into_iter()
            .find(|b| b.external_chat_id == chat_id && b.external_thread_id.as_deref() == thread_id)
        {
            return Ok(existing);
        }
        if self.cfg.allowed_actor_ids.is_empty() {
            return Err(ServiceError::permission_denied(
                "no binding and no allowed_actor_ids configured",
            ));
        }
        let policy = if thread_id.is_some() {
            pb::RoutingPolicy::WorkspaceThreadPerSession as i32
        } else {
            pb::RoutingPolicy::SwitchableInbox as i32
        };
        self.rpc
            .channel()
            .upsert_binding(pb::UpsertBindingRequest {
                id: None,
                channel_id: self.cfg.channel_id.clone(),
                external_chat_id: chat_id.to_string(),
                external_thread_id: thread_id.map(str::to_string),
                routing_policy: policy,
                workspace_id: self.cfg.default_workspace_id.clone(),
                session_id: None,
                allowed_actor_ids: self.cfg.allowed_actor_ids.clone(),
                allow_approvals: self.cfg.allow_approvals,
            })
            .await
    }

    async fn ensure_binding_watcher(&self, binding: pb::ChannelBinding, cancel: CancelToken) {
        let Some(session_id) = binding.session_id.clone() else {
            return;
        };
        let key = format!("{}:{session_id}", binding.id);
        {
            let mut set = self.active_watchers.lock().await;
            if !set.insert(key.clone()) {
                return;
            }
        }
        let rpc = self.rpc.clone();
        let cfg = self.cfg.clone();
        let watchers = Arc::clone(&self.active_watchers);
        tokio::spawn(async move {
            let adapter = TelegramAdapter {
                cfg,
                rpc: rpc.clone(),
                active_watchers: watchers.clone(),
            };
            let after_seq = binding
                .session_delivered_seqs
                .get(&session_id)
                .copied()
                .unwrap_or(0);
            let Ok(mut stream) = rpc
                .subscribe_session(pb::SubscribeSessionRequest {
                    session_id: session_id.clone(),
                    start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(
                        after_seq,
                    )),
                    include_ephemeral: false,
                    run_id: None,
                })
                .await
            else {
                watchers.lock().await.remove(&key);
                return;
            };
            let mut delivered_ix: HashMap<String, bool> = HashMap::new();
            loop {
                let next = tokio::select! {
                    _ = cancel.cancelled() => break,
                    item = stream.next() => item,
                };
                let Some(Ok(ev)) = next else { break };
                match ev.payload {
                    Some(pb::session_event::Payload::ItemAdded(item)) => {
                        if let Some(pb::timeline_item::Body::AssistantMessage(msg)) = item.body {
                            let text: String = msg
                                .parts
                                .into_iter()
                                .filter_map(|p| match p.kind {
                                    Some(pb::content_part::Kind::Text(t)) => Some(t),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !text.trim().is_empty() {
                                let _ = adapter
                                    .send_message(
                                        &binding.external_chat_id,
                                        binding.external_thread_id.as_deref(),
                                        &text,
                                        &[],
                                    )
                                    .await;
                            }
                        }
                        if item.seq > 0 {
                            let _ = rpc
                                .channel()
                                .ack_delivery(pb::AckDeliveryRequest {
                                    binding_id: binding.id.clone(),
                                    delivered_seq: item.seq,
                                    session_id: session_id.clone(),
                                })
                                .await;
                        }
                    }
                    Some(pb::session_event::Payload::InteractionRequested(ix))
                        if delivered_ix.insert(ix.id.clone(), true).is_none() =>
                    {
                        let (prompt, buttons) = format_interaction_prompt(&ix);
                        let _ = adapter
                            .send_message(
                                &binding.external_chat_id,
                                binding.external_thread_id.as_deref(),
                                &prompt,
                                &buttons,
                            )
                            .await;
                    }
                    _ => {}
                }
            }
            watchers.lock().await.remove(&key);
        });
    }
}
