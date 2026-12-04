//! Slack Bot Adapter (Socket Mode + Block Kit Interactions + #channel/thread_ts routing).
use crate::{
    agent::CancelToken,
    channels::{
        coalescer::{
            format_interaction_prompt, is_actor_allowed, parse_interaction_callback,
            split_markdown_chunks, SLACK_MAX_CHARS,
        },
        http_json,
    },
    domain::Result,
    rpc::{client::RpcClient, pb},
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackConfig {
    pub bot_token: String,
    pub app_token: String,
    #[serde(default = "default_slack_api_base")]
    pub api_base: String,
    #[serde(default = "default_slack_channel_id")]
    pub channel_id: String,
    #[serde(default = "default_workspace_id")]
    pub default_workspace_id: String,
    #[serde(default)]
    pub allowed_actor_ids: Vec<String>,
    #[serde(default)]
    pub allow_approvals: bool,
}

fn default_slack_api_base() -> String {
    "https://slack.com/api".into()
}
fn default_slack_channel_id() -> String {
    "slack:default".into()
}
fn default_workspace_id() -> String {
    crate::core::model::PERSONAL_WORKSPACE_ID.into()
}

pub struct SlackAdapter {
    cfg: SlackConfig,
    rpc: RpcClient,
    active_watchers: Arc<Mutex<HashSet<String>>>,
}

impl SlackAdapter {
    pub fn new(cfg: SlackConfig, rpc: RpcClient) -> Self {
        Self {
            cfg,
            rpc,
            active_watchers: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    async fn post_message(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        text: &str,
        buttons: &[(String, String)],
    ) -> Result<()> {
        let url = format!(
            "{}/chat.postMessage",
            self.cfg.api_base.trim_end_matches('/')
        );
        let chunks = split_markdown_chunks(text, SLACK_MAX_CHARS);
        let last_idx = chunks.len().saturating_sub(1);
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut body = json!({
                "channel": channel,
                "text": chunk,
            });
            if let Some(ts) = thread_ts {
                body["thread_ts"] = json!(ts);
            }
            if idx == last_idx && !buttons.is_empty() {
                let elements: Vec<Value> = buttons
                    .iter()
                    .map(|(value, label)| {
                        json!({
                            "type": "button",
                            "text": { "type": "plain_text", "text": label },
                            "action_id": value,
                            "value": value,
                        })
                    })
                    .collect();
                body["blocks"] = json!([
                    { "type": "section", "text": { "type": "mrkdwn", "text": chunk } },
                    { "type": "actions", "elements": elements }
                ]);
            }
            let _ = http_json("POST", &url, Some(&self.cfg.bot_token), Some(body)).await?;
        }
        Ok(())
    }

    pub async fn run(self: Arc<Self>, cancel: CancelToken) -> Result<()> {
        self.rpc
            .channel()
            .register_channel(pb::RegisterChannelRequest {
                id: self.cfg.channel_id.clone(),
                kind: pb::ChannelKind::Slack as i32,
                display_name: "Slack Socket Mode".into(),
                capabilities: Some(pb::ChannelCapabilities {
                    streaming_deltas: false,
                    message_edit: true,
                    interactive_buttons: true,
                    threads: true,
                    media_upload: true,
                    max_message_chars: SLACK_MAX_CHARS as u32,
                }),
            })
            .await?;

        while !cancel.is_cancelled() {
            let open_url = format!(
                "{}/apps.connections.open",
                self.cfg.api_base.trim_end_matches('/')
            );
            let Ok(resp) = http_json(
                "POST",
                &open_url,
                Some(&self.cfg.app_token),
                Some(json!({})),
            )
            .await
            else {
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            };
            let Some(ws_url) = resp.get("url").and_then(Value::as_str) else {
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            };
            let Ok((mut ws, _)) = tokio_tungstenite::connect_async(ws_url).await else {
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            };
            while !cancel.is_cancelled() {
                let next = tokio::select! {
                    _ = cancel.cancelled() => break,
                    msg = ws.next() => msg,
                };
                let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt))) = next else {
                    break;
                };
                if let Ok(envelope) = serde_json::from_str::<Value>(&txt) {
                    if let Some(eid) = envelope.get("envelope_id").and_then(Value::as_str) {
                        let ack = json!({ "envelope_id": eid }).to_string();
                        let _ = ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(ack.into()))
                            .await;
                    }
                    let _ = self.handle_envelope(&envelope, cancel.clone()).await;
                }
            }
        }
        Ok(())
    }

    pub async fn handle_envelope(&self, envelope: &Value, cancel: CancelToken) -> Result<()> {
        let kind = envelope.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(payload) = envelope.get("payload") else {
            return Ok(());
        };
        if kind == "interactive" {
            return self.handle_interactive(payload).await;
        }
        if kind != "events_api" {
            return Ok(());
        }
        let Some(event) = payload.get("event") else {
            return Ok(());
        };
        if event.get("bot_id").is_some() {
            return Ok(());
        }
        let Some(channel) = event.get("channel").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(user) = event.get("user").and_then(Value::as_str) else {
            return Ok(());
        };
        let text = event
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            return Ok(());
        }
        let thread_ts = event
            .get("thread_ts")
            .or_else(|| event.get("ts"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let actor_id = format!("slack:{user}");

        let list = self
            .rpc
            .channel()
            .list_bindings(pb::ListBindingsRequest {
                channel_id: Some(self.cfg.channel_id.clone()),
                workspace_id: None,
                session_id: None,
            })
            .await?;
        let binding = match list
            .bindings
            .into_iter()
            .find(|b| b.external_chat_id == channel && b.external_thread_id == thread_ts)
        {
            Some(b) => b,
            None => {
                if self.cfg.allowed_actor_ids.is_empty() {
                    return Ok(());
                }
                let ses = self
                    .rpc
                    .session()
                    .create_session(pb::CreateSessionRequest {
                        workspace_id: self.cfg.default_workspace_id.clone(),
                        title: None,
                        profile_id: None,
                        model: None,
                        isolation: pb::SessionIsolation::SharedDir as i32,
                        policy_override: None,
                        temporary: false,
                    })
                    .await?;
                self.rpc
                    .channel()
                    .upsert_binding(pb::UpsertBindingRequest {
                        id: None,
                        channel_id: self.cfg.channel_id.clone(),
                        external_chat_id: channel.to_string(),
                        external_thread_id: thread_ts.clone(),
                        routing_policy: pb::RoutingPolicy::WorkspaceThreadPerSession as i32,
                        workspace_id: self.cfg.default_workspace_id.clone(),
                        session_id: Some(ses.id),
                        allowed_actor_ids: self.cfg.allowed_actor_ids.clone(),
                        allow_approvals: self.cfg.allow_approvals,
                    })
                    .await?
            }
        };

        if !is_actor_allowed(&binding, &actor_id) {
            return Ok(());
        }
        let Some(session_id) = binding.session_id.clone() else {
            return Ok(());
        };
        self.ensure_binding_watcher(binding.clone(), cancel).await;

        let ts_id = event
            .get("ts")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .to_string();
        self.rpc
            .session()
            .send_input(pb::SendInputRequest {
                session_id,
                idempotency_key: format!("slack:{channel}:{ts_id}"),
                origin: Some(pb::InputOrigin {
                    channel_id: self.cfg.channel_id.clone(),
                    actor_id,
                    actor_name: user.to_string(),
                    external_message_id: Some(ts_id),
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

    async fn handle_interactive(&self, payload: &Value) -> Result<()> {
        let user = payload
            .get("user")
            .and_then(|u| u.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let actor_id = format!("slack:{user}");
        let channel = payload
            .get("channel")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(actions) = payload.get("actions").and_then(Value::as_array) else {
            return Ok(());
        };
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
                b.external_chat_id == channel && b.allow_approvals && is_actor_allowed(b, &actor_id)
            })
            .collect();
        if matching_bindings.is_empty() {
            return Ok(());
        }
        let pending = self
            .rpc
            .interaction()
            .list_pending(pb::ListPendingRequest {
                workspace_id: None,
                session_id: None,
            })
            .await?;
        for act in actions {
            if let Some(val) = act.get("value").and_then(Value::as_str) {
                let actor = pb::InputOrigin {
                    channel_id: self.cfg.channel_id.clone(),
                    actor_id: actor_id.clone(),
                    actor_name: user.to_string(),
                    external_message_id: None,
                };
                if let Some(req) = parse_interaction_callback(val, actor) {
                    let owns_interaction = pending
                        .interactions
                        .iter()
                        .find(|ix| ix.id == req.interaction_id)
                        .is_some_and(|target_ix| {
                            matching_bindings.iter().any(|b| {
                                b.workspace_id == target_ix.workspace_id
                                    && (b.session_id.is_none()
                                        || b.session_id.as_deref()
                                            == Some(target_ix.session_id.as_str())
                                        || b.routing_policy
                                            == pb::RoutingPolicy::WorkspaceThreadPerSession as i32)
                            })
                        });
                    if owns_interaction {
                        let _ = self.rpc.interaction().respond(req).await;
                    }
                }
            }
        }
        Ok(())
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
            let adapter = SlackAdapter {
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
                    session_id,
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
                                    .post_message(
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
                                    session_id: item.session_id.clone(),
                                })
                                .await;
                        }
                    }
                    Some(pb::session_event::Payload::InteractionRequested(ix)) => {
                        let (prompt, buttons) = format_interaction_prompt(&ix);
                        let _ = adapter
                            .post_message(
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
