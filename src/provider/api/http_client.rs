//! Shared HTTP/1.1 + `tokio-rustls` + SSE transport shell for API providers.
//!
//! Uses a dedicated `OnceLock<tokio::runtime::Runtime>` (`api_runtime()`) bridged via
//! `std::thread::scope` so synchronous `Provider` methods never panic inside `#[tokio::test]`
//! single-threaded runtimes.

use super::map_http_status_error;
use crate::{
    agent::CancelToken,
    domain::{ErrorCode, Result, ServiceError},
    service::Emit,
    url_lite::{Host, Url},
};
use bytes::Bytes;
use http::{header, HeaderName, HeaderValue, Method, Request};
use http_body_util::{BodyExt, Empty, Full};
use hyper_util::rt::TokioIo;
use rustls::{ClientConfig, RootCertStore};
use serde_json::{json, Value};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    runtime::Runtime,
};
use tokio_rustls::TlsConnector;

const MAX_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_RETRIES_BEFORE_STREAM: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SseTimeouts {
    pub connect_secs: u64,
    pub first_byte_secs: Option<u64>,
    pub idle_secs: Option<u64>,
    pub max_turn_secs: Option<u64>,
}

impl SseTimeouts {
    pub fn from_request(
        connect_secs: u64,
        default_first_byte_secs: u64,
        request: &crate::domain::TurnRequest,
    ) -> Self {
        let idle_secs = if request.timeout_secs == 0 {
            None
        } else {
            Some(request.timeout_secs)
        };
        let first_byte_secs = match request.first_byte_timeout_secs {
            Some(0) => None,
            Some(v) => Some(v),
            None => Some(default_first_byte_secs),
        };
        let max_turn_secs = match (idle_secs, first_byte_secs) {
            (Some(i), Some(f)) => Some(crate::domain::max_turn_timeout_secs(i.max(f))),
            _ => None,
        };
        Self {
            connect_secs,
            first_byte_secs,
            idle_secs,
            max_turn_secs,
        }
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending::<()>().await,
    }
}

fn min_instant_opt(
    a: Option<tokio::time::Instant>,
    b: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

fn api_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("volvoxcode-api")
            .build()
            .expect("create volvoxcode API tokio runtime")
    })
}

fn tls_config() -> Result<Arc<ClientConfig>> {
    static TLS: OnceLock<std::result::Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let res = TLS.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        let loaded = rustls_native_certs::load_native_certs();
        for cert in loaded.certs {
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            return Err("no native TLS root certificates available".into());
        }
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("TLS protocol config failed: {e}"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    });
    res.clone()
        .map_err(|e| ServiceError::new(ErrorCode::TransportDisconnected, "tls", e))
}

fn run_on_api_runtime<F, T>(fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>> + Send,
    T: Send,
{
    std::thread::scope(|scope| {
        scope
            .spawn(move || api_runtime().block_on(fut))
            .join()
            .map_err(|_| {
                ServiceError::new(ErrorCode::Internal, "http", "API worker thread panicked")
            })?
    })
}

async fn connect_stream(url: &Url, connect_timeout: Duration) -> Result<Box<dyn AsyncStream>> {
    let host_str = match url.host() {
        Some(Host::Domain(d)) => d.to_owned(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => ip.to_string(),
        None => return Err(ServiceError::invalid("API URL missing host")),
    };
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ServiceError::invalid("API URL missing port"))?;
    let tcp = tokio::time::timeout(
        connect_timeout,
        TcpStream::connect((host_str.as_str(), port)),
    )
    .await
    .map_err(|_| {
        ServiceError::new(
            ErrorCode::DeadlineExceeded,
            "connect",
            format!("timed out connecting to {host_str}:{port}"),
        )
    })?
    .map_err(|e| {
        ServiceError::new(
            ErrorCode::TransportDisconnected,
            "connect",
            format!("failed connecting to {host_str}:{port}: {e}"),
        )
    })?;
    let _ = tcp.set_nodelay(true);

    if url.scheme() == "https" {
        let connector = TlsConnector::from(tls_config()?);
        let server_name = rustls::pki_types::ServerName::try_from(host_str.clone())
            .map_err(|_| ServiceError::invalid(format!("invalid TLS server name '{host_str}'")))?;
        let tls = tokio::time::timeout(connect_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| {
                ServiceError::new(
                    ErrorCode::DeadlineExceeded,
                    "tls",
                    format!("TLS handshake timed out for {host_str}:{port}"),
                )
            })?
            .map_err(|e| {
                ServiceError::new(
                    ErrorCode::TransportDisconnected,
                    "tls",
                    format!("TLS handshake failed for {host_str}:{port}: {e}"),
                )
            })?;
        Ok(Box::new(tls))
    } else {
        Ok(Box::new(tcp))
    }
}

fn host_header_value(url: &Url) -> Result<String> {
    let host = match url.host() {
        Some(Host::Domain(d)) => d.to_owned(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => format!("[{ip}]"),
        None => return Err(ServiceError::invalid("API URL missing host")),
    };
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

fn apply_headers(
    builder: http::request::Builder,
    url: &Url,
    headers: &[(String, String)],
) -> Result<http::request::Builder> {
    let mut b = builder
        .header(header::HOST, host_header_value(url)?)
        .header(header::CONNECTION, "close")
        .header(header::ACCEPT_ENCODING, "identity");
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .map_err(|_| ServiceError::invalid(format!("invalid HTTP header name '{k}'")))?;
        let val = HeaderValue::from_str(v)
            .map_err(|_| ServiceError::invalid(format!("invalid HTTP header value for '{k}'")))?;
        b = b.header(name, val);
    }
    Ok(b)
}

fn parse_retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let raw = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.min(30)))
}

fn backoff_delay(attempt: usize, retry_after: Option<Duration>) -> Duration {
    if let Some(d) = retry_after {
        return d;
    }
    let base_ms = 300u64.saturating_mul(1u64 << attempt);
    let jitter = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_millis() as u64)
        % 200;
    Duration::from_millis(base_ms + jitter)
}

async fn sleep_retry_backoff(
    delay: Duration,
    cancel: &CancelToken,
    hard_deadline: Option<tokio::time::Instant>,
) -> Result<()> {
    let wake = tokio::time::Instant::now() + delay;
    if hard_deadline.is_some_and(|d| wake >= d) {
        return Err(ServiceError::new(
            ErrorCode::DeadlineExceeded,
            "http",
            "turn deadline exceeded before retry",
        ));
    }
    tokio::select! {
        _ = tokio::time::sleep_until(wake) => Ok(()),
        _ = cancel.cancelled() => Err(ServiceError::new(ErrorCode::Cancelled, "http", "cancelled")),
    }
}

pub fn get_json(
    url_str: &str,
    headers: &[(String, String)],
    connect_secs: u64,
    timeout_secs: u64,
    cancel: CancelToken,
) -> Result<Value> {
    let url =
        Url::parse(url_str).map_err(|e| ServiceError::invalid(format!("invalid URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ServiceError::invalid("API URL must use http or https"));
    }
    let headers = headers.to_vec();
    run_on_api_runtime(async move {
        let stream = connect_stream(&url, Duration::from_secs(connect_secs.max(1))).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                ServiceError::new(ErrorCode::TransportDisconnected, "http", e.to_string())
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = apply_headers(
            Request::builder()
                .method(Method::GET)
                .uri(url.path_and_query()),
            &url,
            &headers,
        )?
        .header(header::ACCEPT, "application/json")
        .body(Empty::<Bytes>::new())
        .map_err(|e| ServiceError::invalid(e.to_string()))?;

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(ServiceError::new(ErrorCode::Cancelled, "http", "cancelled")),
            res = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), sender.send_request(req)) => {
                res.map_err(|_| ServiceError::new(ErrorCode::DeadlineExceeded, "http", "GET /models timed out"))?
                    .map_err(|e| ServiceError::new(ErrorCode::TransportDisconnected, "http", e.to_string()))?
            }
        };
        let status = resp.status().as_u16();
        let body_bytes = tokio::select! {
            _ = cancel.cancelled() => return Err(ServiceError::new(ErrorCode::Cancelled, "http", "cancelled")),
            res = tokio::time::timeout(
                Duration::from_secs(timeout_secs.max(1)),
                resp.into_body().collect(),
            ) => {
                res.map_err(|_| ServiceError::new(ErrorCode::DeadlineExceeded, "http", "reading response body timed out"))?
                    .map_err(|e| ServiceError::new(ErrorCode::TransportDisconnected, "http", e.to_string()))?
                    .to_bytes()
            }
        };
        if body_bytes.len() > MAX_JSON_RESPONSE_BYTES {
            return Err(ServiceError::invalid("API JSON response exceeds 16 MiB"));
        }
        let text = String::from_utf8_lossy(&body_bytes);
        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, &text));
        }
        serde_json::from_str(&text).map_err(|e| {
            ServiceError::new(
                ErrorCode::TransportDisconnected,
                "http",
                format!("invalid JSON from {url_str}: {e}"),
            )
        })
    })
}

pub fn post_sse(
    url_str: &str,
    headers: &[(String, String)],
    body: &Value,
    timeouts: SseTimeouts,
    cancel: CancelToken,
    emit: Emit<'_>,
    mut on_data: impl FnMut(&str, Emit<'_>) -> Result<()>,
) -> Result<()> {
    let url =
        Url::parse(url_str).map_err(|e| ServiceError::invalid(format!("invalid URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ServiceError::invalid("API URL must use http or https"));
    }
    let payload = serde_json::to_vec(body).map_err(ServiceError::storage)?;
    let headers = headers.to_vec();

    // Bridge SSE lines from the dedicated multi-thread API runtime to the synchronous `on_data`
    // and `emit` callbacks via a bounded channel inside `std::thread::scope`.
    enum StreamMsg {
        PrefillHeartbeat(u64),
        ServerKeepAlive,
        SseData(String),
        Done,
        Err(ServiceError),
    }
    let (tx, rx) = std::sync::mpsc::channel::<StreamMsg>();
    let local_cancel = CancelToken::new();

    std::thread::scope(|scope| {
        let cancel_bg = cancel.clone();
        let local_cancel_bg = local_cancel.clone();
        let handle = scope.spawn(move || {
            api_runtime().block_on(async move {
                let turn_start = Instant::now();
                let hard_deadline = timeouts
                    .max_turn_secs
                    .map(|s| tokio::time::Instant::now() + Duration::from_secs(s.max(1)));

                let mut resp_opt = None;
                let mut first_byte_deadline = min_instant_opt(
                    timeouts
                        .first_byte_secs
                        .map(|s| tokio::time::Instant::now() + Duration::from_secs(s.max(1))),
                    hard_deadline,
                );
                for attempt in 0..=MAX_RETRIES_BEFORE_STREAM {
                    if cancel_bg.is_cancelled() {
                        let _ = tx.send(StreamMsg::Err(ServiceError::new(
                            ErrorCode::Cancelled,
                            "http",
                            "cancelled",
                        )));
                        return;
                    }
                    let stream = match connect_stream(&url, Duration::from_secs(timeouts.connect_secs.max(1))).await {
                        Ok(s) => s,
                        Err(err) => {
                            if attempt < MAX_RETRIES_BEFORE_STREAM && err.code == ErrorCode::TransportDisconnected {
                                if let Err(sleep_err) = sleep_retry_backoff(backoff_delay(attempt, None), &cancel_bg, hard_deadline).await {
                                    let _ = tx.send(StreamMsg::Err(sleep_err));
                                    return;
                                }
                                continue;
                            }
                            let _ = tx.send(StreamMsg::Err(err));
                            return;
                        }
                    };
                    let (mut sender, conn) = match hyper::client::conn::http1::handshake(TokioIo::new(stream)).await {
                        Ok(pair) => pair,
                        Err(e) => {
                            if attempt < MAX_RETRIES_BEFORE_STREAM {
                                if let Err(sleep_err) = sleep_retry_backoff(backoff_delay(attempt, None), &cancel_bg, hard_deadline).await {
                                    let _ = tx.send(StreamMsg::Err(sleep_err));
                                    return;
                                }
                                continue;
                            }
                            let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                ErrorCode::TransportDisconnected,
                                "http",
                                e.to_string(),
                            )));
                            return;
                        }
                    };
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    let req = match apply_headers(
                        Request::builder()
                            .method(Method::POST)
                            .uri(url.path_and_query()),
                        &url,
                        &headers,
                    ) {
                        Ok(b) => match b
                            .header(header::CONTENT_TYPE, "application/json")
                            .header(header::ACCEPT, "text/event-stream")
                            .body(Full::new(Bytes::from(payload.clone())))
                        {
                            Ok(r) => r,
                            Err(e) => {
                                let _ = tx.send(StreamMsg::Err(ServiceError::invalid(e.to_string())));
                                return;
                            }
                        },
                        Err(err) => {
                            let _ = tx.send(StreamMsg::Err(err));
                            return;
                        }
                    };

                    // Wait for first response headers (prefill phase) while emitting 10s heartbeats.
                    first_byte_deadline = min_instant_opt(
                        timeouts
                            .first_byte_secs
                            .map(|s| tokio::time::Instant::now() + Duration::from_secs(s.max(1))),
                        hard_deadline,
                    );
                    let mut resp_fut = std::pin::pin!(sender.send_request(req));
                    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
                    heartbeat.tick().await;
                    let resp_res = loop {
                        tokio::select! {
                            res = &mut resp_fut => break Ok(res),
                            _ = heartbeat.tick() => {
                                let elapsed = turn_start.elapsed().as_secs();
                                let _ = tx.send(StreamMsg::PrefillHeartbeat(elapsed));
                            }
                            _ = sleep_until_opt(first_byte_deadline) => {
                                let label = timeouts
                                    .first_byte_secs
                                    .map(|s| format!("{s}s"))
                                    .unwrap_or_else(|| "turn deadline".to_owned());
                                break Err(ServiceError::new(
                                    ErrorCode::DeadlineExceeded,
                                    "prefill",
                                    format!("timed out waiting {label} for first byte"),
                                ));
                            }
                            _ = cancel_bg.cancelled() => {
                                break Err(ServiceError::new(ErrorCode::Cancelled, "prefill", "cancelled"));
                            }
                        }
                    };
                    let resp = match resp_res {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            if attempt < MAX_RETRIES_BEFORE_STREAM {
                                if let Err(sleep_err) = sleep_retry_backoff(backoff_delay(attempt, None), &cancel_bg, hard_deadline).await {
                                    let _ = tx.send(StreamMsg::Err(sleep_err));
                                    return;
                                }
                                continue;
                            }
                            let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                ErrorCode::TransportDisconnected,
                                "http",
                                e.to_string(),
                            )));
                            return;
                        }
                        Err(err) => {
                            let _ = tx.send(StreamMsg::Err(err));
                            return;
                        }
                    };
                    let status = resp.status().as_u16();
                    if (200..300).contains(&status) {
                        resp_opt = Some(resp);
                        break;
                    }
                    let retry_after = parse_retry_after(resp.headers());
                    let mut err_buf = Vec::new();
                    let mut err_body = resp.into_body();
                    let err_deadline = min_instant_opt(
                        Some(tokio::time::Instant::now() + Duration::from_secs(10)),
                        hard_deadline,
                    );
                    while err_buf.len() < MAX_ERROR_BODY_BYTES {
                        let next_frame = tokio::select! {
                            f = err_body.frame() => f,
                            _ = sleep_until_opt(err_deadline) => None,
                            _ = cancel_bg.cancelled() => None,
                            _ = local_cancel_bg.cancelled() => None,
                        };
                        match next_frame {
                            Some(Ok(frame)) => {
                                if let Some(chunk) = frame.data_ref() {
                                    let take = (MAX_ERROR_BODY_BYTES - err_buf.len()).min(chunk.len());
                                    err_buf.extend_from_slice(&chunk[..take]);
                                }
                            }
                            _ => break,
                        }
                    }
                    let err_text = String::from_utf8_lossy(&err_buf);
                    let mapped = map_http_status_error(status, &err_text);
                    let retryable = matches!(status, 429 | 500 | 502 | 503 | 504);
                    if retryable && attempt < MAX_RETRIES_BEFORE_STREAM {
                        if let Err(sleep_err) = sleep_retry_backoff(backoff_delay(attempt, retry_after), &cancel_bg, hard_deadline).await {
                            let _ = tx.send(StreamMsg::Err(sleep_err));
                            return;
                        }
                        continue;
                    }
                    let _ = tx.send(StreamMsg::Err(mapped));
                    return;
                }

                let Some(mut resp) = resp_opt else {
                    return;
                };

                let is_json_response = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));
                if is_json_response {
                    let mut json_buf = Vec::new();
                    loop {
                        let frame_res = tokio::select! {
                            frame = resp.frame() => frame,
                            _ = sleep_until_opt(hard_deadline) => {
                                let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                    ErrorCode::DeadlineExceeded,
                                    "stream",
                                    "timed out reading JSON completion response",
                                )));
                                return;
                            }
                            _ = cancel_bg.cancelled() => {
                                let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                    ErrorCode::Cancelled,
                                    "stream",
                                    "cancelled",
                                )));
                                return;
                            }
                            _ = local_cancel_bg.cancelled() => return,
                        };
                        match frame_res {
                            Some(Ok(frame)) => {
                                if let Some(chunk) = frame.data_ref() {
                                    if json_buf.len() + chunk.len() > MAX_JSON_RESPONSE_BYTES {
                                        let _ = tx.send(StreamMsg::Err(ServiceError::invalid(
                                            "API JSON response exceeds 16 MiB",
                                        )));
                                        return;
                                    }
                                    json_buf.extend_from_slice(chunk);
                                }
                            }
                            Some(Err(e)) => {
                                let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                    ErrorCode::TransportDisconnected,
                                    "stream",
                                    e.to_string(),
                                )));
                                return;
                            }
                            None => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&json_buf).into_owned();
                    if !text.trim().is_empty() {
                        let _ = tx.send(StreamMsg::SseData(text));
                    }
                    let _ = tx.send(StreamMsg::Done);
                    return;
                }

                // Stream SSE frames using raw byte buffering so multi-byte UTF-8 sequences
                // split across TCP packets decode cleanly. Until the first data chunk arrives,
                // keep applying `first_byte_deadline` and prefill heartbeats (covers servers
                // that flush 200 OK headers immediately before running GPU prefill).
                let mut buf = Vec::<u8>::new();
                let mut event_data = Vec::<String>::new();
                let mut received_first_data = false;
                let mut prefill_heartbeat = tokio::time::interval(Duration::from_secs(10));
                prefill_heartbeat.tick().await;
                loop {
                    let frame_deadline = if received_first_data {
                        min_instant_opt(
                            timeouts
                                .idle_secs
                                .map(|s| tokio::time::Instant::now() + Duration::from_secs(s.max(1))),
                            hard_deadline,
                        )
                    } else {
                        first_byte_deadline
                    };
                    let frame_res = loop {
                        tokio::select! {
                            frame = resp.frame() => break frame,
                            _ = prefill_heartbeat.tick(), if !received_first_data => {
                                let elapsed = turn_start.elapsed().as_secs();
                                let _ = tx.send(StreamMsg::PrefillHeartbeat(elapsed));
                            }
                            _ = sleep_until_opt(frame_deadline) => {
                                let (stage, msg) = if received_first_data {
                                    ("stream", "SSE stream idle timeout exceeded".to_owned())
                                } else {
                                    let label = timeouts
                                        .first_byte_secs
                                        .map(|s| format!("{s}s"))
                                        .unwrap_or_else(|| "turn deadline".to_owned());
                                    ("prefill", format!("timed out waiting {label} for first byte"))
                                };
                                let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                    ErrorCode::DeadlineExceeded,
                                    stage,
                                    msg,
                                )));
                                return;
                            }
                            _ = cancel_bg.cancelled() => {
                                let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                    ErrorCode::Cancelled,
                                    "stream",
                                    "cancelled",
                                )));
                                return;
                            }
                            _ = local_cancel_bg.cancelled() => return,
                        }
                    };
                    match frame_res {
                        Some(Ok(frame)) => {
                            if let Some(chunk) = frame.data_ref() {
                                if !chunk.is_empty() {
                                    received_first_data = true;
                                }
                                buf.extend_from_slice(chunk);
                                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                                    let mut line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                                    line_bytes.pop(); // drop '\n'
                                    if line_bytes.last() == Some(&b'\r') {
                                        line_bytes.pop();
                                    }
                                    let line = String::from_utf8_lossy(&line_bytes);
                                    if line.is_empty() {
                                        if !event_data.is_empty() {
                                            let joined = event_data.join("\n");
                                            event_data.clear();
                                            if tx.send(StreamMsg::SseData(joined)).is_err() {
                                                return;
                                            }
                                        }
                                    } else if line.starts_with(':') {
                                        if tx.send(StreamMsg::ServerKeepAlive).is_err() {
                                            return;
                                        }
                                    } else if let Some(rest) = line.strip_prefix("data:") {
                                        event_data.push(rest.trim_start().to_owned());
                                    }
                                }
                            }
                        }
                        Some(Err(e)) => {
                            let _ = tx.send(StreamMsg::Err(ServiceError::new(
                                ErrorCode::TransportDisconnected,
                                "stream",
                                e.to_string(),
                            )));
                            return;
                        }
                        None => {
                            if !buf.is_empty() {
                                let trailing = String::from_utf8_lossy(&buf);
                                let trimmed = trailing.trim();
                                if let Some(rest) = trimmed.strip_prefix("data:") {
                                    event_data.push(rest.trim_start().to_owned());
                                }
                            }
                            if !event_data.is_empty() {
                                let joined = event_data.join("\n");
                                let _ = tx.send(StreamMsg::SseData(joined));
                            }
                            let _ = tx.send(StreamMsg::Done);
                            return;
                        }
                    }
                }
            });
        });

        const KEEPALIVE_EMIT_MIN_INTERVAL: Duration = Duration::from_secs(5);
        let mut last_keepalive_emit: Option<Instant> = None;
        let mut outcome = Ok(());
        while let Ok(msg) = rx.recv() {
            match msg {
                StreamMsg::PrefillHeartbeat(elapsed_secs) => {
                    if let Err(e) = emit(
                        "provider_stage",
                        json!({
                            "stage": "prefill",
                            "elapsed_secs": elapsed_secs,
                            "detail": format!("prefill ({elapsed_secs}s)")
                        }),
                    ) {
                        outcome = Err(e);
                        break;
                    }
                }
                StreamMsg::ServerKeepAlive => {
                    if last_keepalive_emit
                        .is_none_or(|t| t.elapsed() >= KEEPALIVE_EMIT_MIN_INTERVAL)
                    {
                        last_keepalive_emit = Some(Instant::now());
                        if let Err(e) = emit("stream_alive", json!({})) {
                            outcome = Err(e);
                            break;
                        }
                    }
                }
                StreamMsg::SseData(data) => {
                    if let Err(e) = on_data(&data, emit) {
                        outcome = Err(e);
                        break;
                    }
                }
                StreamMsg::Done => break,
                StreamMsg::Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        local_cancel.cancel();
        drop(rx);
        let _ = handle.join();
        outcome
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::TurnRequest;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn sse_timeouts_from_request_maps_unlimited_and_overrides() {
        let mut req = TurnRequest::text("hi");
        req.timeout_secs = 300;
        req.first_byte_timeout_secs = None;
        let default_t = SseTimeouts::from_request(10, 120, &req);
        assert_eq!(default_t.first_byte_secs, Some(120));
        assert_eq!(default_t.idle_secs, Some(300));
        assert!(default_t.max_turn_secs.is_some());

        req.timeout_secs = 600;
        req.first_byte_timeout_secs = Some(600);
        let custom_t = SseTimeouts::from_request(10, 120, &req);
        assert_eq!(custom_t.first_byte_secs, Some(600));
        assert_eq!(custom_t.idle_secs, Some(600));
        assert!(custom_t.max_turn_secs.is_some());

        req.timeout_secs = 0;
        req.first_byte_timeout_secs = Some(0);
        let unlimited_t = SseTimeouts::from_request(10, 120, &req);
        assert_eq!(unlimited_t.first_byte_secs, None);
        assert_eq!(unlimited_t.idle_secs, None);
        assert_eq!(unlimited_t.max_turn_secs, None);
    }

    #[test]
    fn post_sse_emits_stream_alive_for_comments_with_unlimited_timeouts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = sock.read(&mut req_buf);
            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Connection: close\r\n\r\n",
                ": keep-alive\n\n",
                "data: {\"chunk\":\"ok\"}\n\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();
        });

        let mut events = Vec::new();
        let mut data_chunks = Vec::new();
        let url = format!("http://{addr}/v1/chat");
        post_sse(
            &url,
            &[],
            &json!({"stream": true}),
            SseTimeouts {
                connect_secs: 5,
                first_byte_secs: None,
                idle_secs: None,
                max_turn_secs: None,
            },
            CancelToken::new(),
            &mut |kind, _| {
                events.push(kind.to_owned());
                Ok(())
            },
            |data, _| {
                data_chunks.push(data.to_owned());
                Ok(())
            },
        )
        .unwrap();
        server.join().unwrap();

        assert!(
            events.iter().any(|e| e == "stream_alive"),
            "expected stream_alive event for SSE comment keep-alive, got: {events:?}"
        );
        assert_eq!(data_chunks, vec!["{\"chunk\":\"ok\"}"]);
    }
}
