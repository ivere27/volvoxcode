//! External messaging channel adapters (Telegram, Slack) & shared HTTP/coalescer utilities.
pub mod coalescer;
pub mod slack;
pub mod telegram;

use crate::{
    agent::CancelToken,
    domain::{Result, ServiceError},
    rpc::client::RpcClient,
    url_lite::Url,
};
use bytes::Bytes;
use http::{header, Method, Request};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::Path, sync::Arc};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelsConfig {
    pub telegram: Option<telegram::TelegramConfig>,
    pub slack: Option<slack::SlackConfig>,
}

impl ChannelsConfig {
    /// Loads optional channel adapter config from `<app_dir>/channels.json` and env overrides.
    pub fn load(app_dir: &Path) -> Self {
        let mut cfg: Self = std::fs::read_to_string(app_dir.join("channels.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if cfg.telegram.is_none() {
            if let Ok(token) = std::env::var("VOLVOXCODE_TELEGRAM_BOT_TOKEN") {
                if !token.trim().is_empty() {
                    let allowed = std::env::var("VOLVOXCODE_TELEGRAM_ALLOWED_ACTORS")
                        .unwrap_or_default()
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    cfg.telegram = Some(telegram::TelegramConfig {
                        bot_token: token,
                        api_base: "https://api.telegram.org".into(),
                        channel_id: "telegram:default".into(),
                        default_workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                        allowed_actor_ids: allowed,
                        allow_approvals: true,
                    });
                }
            }
        }
        if cfg.slack.is_none() {
            if let (Ok(bot_token), Ok(app_token)) = (
                std::env::var("VOLVOXCODE_SLACK_BOT_TOKEN"),
                std::env::var("VOLVOXCODE_SLACK_APP_TOKEN"),
            ) {
                if !bot_token.trim().is_empty() && !app_token.trim().is_empty() {
                    let allowed = std::env::var("VOLVOXCODE_SLACK_ALLOWED_ACTORS")
                        .unwrap_or_default()
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    cfg.slack = Some(slack::SlackConfig {
                        bot_token,
                        app_token,
                        api_base: "https://slack.com/api".into(),
                        channel_id: "slack:default".into(),
                        default_workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                        allowed_actor_ids: allowed,
                        allow_approvals: true,
                    });
                }
            }
        }
        cfg
    }

    pub fn spawn_enabled(self, rpc: RpcClient, cancel: CancelToken) {
        if let Some(tg_cfg) = self.telegram {
            let adapter = Arc::new(telegram::TelegramAdapter::new(tg_cfg, rpc.clone()));
            let c = cancel.clone();
            tokio::spawn(async move {
                let _ = adapter.run(c).await;
            });
        }
        if let Some(sl_cfg) = self.slack {
            let adapter = Arc::new(slack::SlackAdapter::new(sl_cfg, rpc));
            tokio::spawn(async move {
                let _ = adapter.run(cancel).await;
            });
        }
    }
}

/// Minimal async HTTP/1.1 JSON client (supports both http:// mock servers and https:// APIs).
pub(crate) async fn http_json(
    method: &str,
    raw_url: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Result<Value> {
    let url = Url::parse(raw_url).map_err(|e| ServiceError::invalid(e.to_string()))?;
    let is_https = url.scheme() == "https";
    let host = url
        .host_str()
        .ok_or_else(|| ServiceError::invalid("missing host in URL"))?
        .to_string();
    let port = url
        .port_or_known_default()
        .unwrap_or(if is_https { 443 } else { 80 });
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };

    let bytes = match body {
        Some(v) => Bytes::from(serde_json::to_vec(&v).map_err(ServiceError::storage)?),
        None => Bytes::new(),
    };
    let mut req_builder = Request::builder()
        .method(
            method
                .parse::<Method>()
                .map_err(|e| ServiceError::invalid(e.to_string()))?,
        )
        .uri(&path_and_query)
        .header(header::HOST, format!("{host}:{port}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(tok) = bearer {
        req_builder = req_builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = req_builder
        .body(Full::new(bytes))
        .map_err(ServiceError::storage)?;

    let tcp = TcpStream::connect((host.as_str(), port))
        .await
        .map_err(ServiceError::storage)?;

    let resp = if is_https {
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(ServiceError::storage)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
        let server_name =
            rustls::pki_types::ServerName::try_from(host).map_err(ServiceError::storage)?;
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(ServiceError::storage)?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls_stream))
            .await
            .map_err(ServiceError::storage)?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        sender
            .send_request(req)
            .await
            .map_err(ServiceError::storage)?
    } else {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .map_err(ServiceError::storage)?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        sender
            .send_request(req)
            .await
            .map_err(ServiceError::storage)?
    };

    let body_bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(ServiceError::storage)?
        .to_bytes();
    if body_bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&body_bytes).map_err(ServiceError::storage)
}
