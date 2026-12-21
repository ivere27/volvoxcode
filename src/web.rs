//! Workspace-local HTTP web_fetch tool, plus shared URL/SSRF and single-pass HTML helpers.
use crate::{
    agent::CancelToken,
    url_lite::{Host, Url},
};
use flate2::read::{GzDecoder, ZlibDecoder};
use http_body_util::{BodyExt, Empty};
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    sync::OnceLock,
    time::Duration,
};
use tokio::net::TcpStream;

pub const DEFAULT_WEB_MAX_CHARS: usize = 12_000;
const MAX_WEB_MAX_CHARS: usize = 16_000;
const MIN_WEB_MAX_CHARS: usize = 200;
const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ATTACH_FETCH_BYTES: usize = 25 * 1024 * 1024;
const _: () = assert!((MAX_ATTACH_FETCH_BYTES as u64) <= crate::domain::MAX_ARTIFACT_BYTES);
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const ATTACH_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchCaller {
    Tool,
    UserAttachment,
}

/// Exclusively owns a downloaded temporary file and its dedicated directory.
/// Intentionally non-`Clone` so Drop deletes the file and directory exactly once
/// on success, error, or task cancellation.
#[derive(Debug)]
pub struct FetchedTempFile {
    pub path: std::path::PathBuf,
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub content_disposition: Option<String>,
    pub size: u64,
    cleanup_dir: Option<std::path::PathBuf>,
}

impl Drop for FetchedTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(dir) = &self.cleanup_dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

pub fn allow_private_env() -> bool {
    matches!(
        std::env::var("VOLVOXCODE_ALLOW_PRIVATE_FETCH").as_deref(),
        Ok("1" | "true" | "yes")
    )
}

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || octets[0] == 0
        || octets[0] >= 240
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || is_cgnat
        || is_benchmark
}

pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_ipv4(mapped);
            }
            let segments = v6.segments();
            // Allow ordinary global unicast, excluding special-purpose and
            // translation/tunneling prefixes that can encode private IPv4.
            (segments[0] & 0xe000) != 0x2000
                || (segments[0] == 0x2001 && segments[1] < 0x0200)
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || segments[0] == 0x2002
                || (segments[0] == 0x3fff && segments[1] < 0x1000)
        }
    }
}

pub fn validate_http_url(raw: &str, allow_private: bool) -> Result<Url, String> {
    let parsed = Url::parse(raw.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported URL scheme '{}'; only http and https are allowed",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URLs containing credentials are not allowed".into());
    }
    let host = parsed.host().ok_or("URL missing host")?;
    if !allow_private {
        match host {
            Host::Domain(domain) => {
                let lower = domain.trim_end_matches('.').to_ascii_lowercase();
                if lower == "localhost"
                    || lower.ends_with(".localhost")
                    || lower.ends_with(".local")
                {
                    return Err(format!("blocked non-public host '{domain}'"));
                }
            }
            Host::Ipv4(v4) if is_disallowed_ip(IpAddr::V4(v4)) => {
                return Err(format!("blocked non-public IP address {v4}"));
            }
            Host::Ipv6(v6) if is_disallowed_ip(IpAddr::V6(v6)) => {
                return Err(format!("blocked non-public IP address [{v6}]"));
            }
            Host::Ipv4(_) | Host::Ipv6(_) => {}
        }
    }
    Ok(parsed)
}

fn resolve_and_validate_addrs(url: &Url, allow_private: bool) -> Result<Vec<SocketAddr>, String> {
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL missing port".to_string())?;
    let host_for_resolve = match url.host() {
        Some(Host::Domain(d)) => d.to_string(),
        Some(Host::Ipv4(ip)) => {
            if !allow_private && is_disallowed_ip(IpAddr::V4(ip)) {
                return Err(format!("blocked non-public IP address {ip}"));
            }
            return Ok(vec![SocketAddr::new(IpAddr::V4(ip), port)]);
        }
        Some(Host::Ipv6(ip)) => {
            if !allow_private && is_disallowed_ip(IpAddr::V6(ip)) {
                return Err(format!("blocked non-public IP address [{ip}]"));
            }
            return Ok(vec![SocketAddr::new(IpAddr::V6(ip), port)]);
        }
        None => return Err("URL missing host".into()),
    };

    let addrs: Vec<SocketAddr> = (host_for_resolve.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve host '{host_for_resolve}': {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("no addresses resolved for '{host_for_resolve}'"));
    }
    if !allow_private {
        for addr in &addrs {
            if is_disallowed_ip(addr.ip()) {
                return Err(format!(
                    "blocked non-public address {} resolved for '{host_for_resolve}'",
                    addr.ip()
                ));
            }
        }
    }
    Ok(addrs)
}

/// Validate the addresses a browser navigation can resolve, in addition to URL syntax.
/// Browser callers must apply this policy to redirects and subrequests as well.
pub(crate) fn validate_public_url(raw: &str, allow_private: bool) -> Result<Url, String> {
    let url = validate_http_url(raw, allow_private)?;
    if !allow_private {
        resolve_and_validate_addrs(&url, false)?;
    }
    Ok(url)
}

/// Validates a URL against `ExecutionPolicy` (`NetworkChannel::WebFetch`) before
/// dispatching to `browser_fetch` (checks scheme, `web_fetch_mode`, cloud metadata,
/// `deny_domains`, `allow_domains`/`builtin_web_allowlist`, and literal IPs without
/// requiring live DNS for mocked domain tests; CDP enforces full DNS+IP validation).
pub(crate) fn validate_url_with_policy_sync(
    raw: &str,
    policy: &crate::agent::sandbox::ExecutionPolicy,
) -> Result<Url, String> {
    let allow_private_syntax = policy.is_yolo()
        || policy.sandbox.network.private_network
            != crate::agent::sandbox::PrivateNetworkPolicy::Deny
        || !policy.sandbox.network.allow_cidrs.is_empty();
    let url = validate_http_url(raw, allow_private_syntax)?;
    if policy.is_yolo() {
        return Ok(url);
    }
    let host_str = url
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL missing port".to_string())?;
    let clean_host = host_str
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');

    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        let addrs = [SocketAddr::new(ip, port)];
        return match crate::agent::sandbox::authorize_with_resolved_ips(
            policy,
            clean_host,
            port,
            &addrs,
            crate::agent::sandbox::NetworkChannel::WebFetch,
            "GET",
            false,
        ) {
            crate::agent::sandbox::NetworkVerdict::Allowed { .. } => Ok(url),
            crate::agent::sandbox::NetworkVerdict::DeniedHard { reason } => Err(reason),
            crate::agent::sandbox::NetworkVerdict::NeedsEscalation {
                target_resource,
                risk_warning,
                ..
            } => Err(format!(
                "Network access to '{target_resource}' is not allowed by current policy{}",
                risk_warning
                    .as_deref()
                    .map(|w| format!(" ({w})"))
                    .unwrap_or_default()
            )),
        };
    }

    // Domain-level policy checks (DNS + IP pinning is enforced by CDP/validate_request_with_policy)
    let net = &policy.sandbox.network;
    if crate::agent::sandbox::is_cloud_metadata_host(clean_host) {
        return Err(format!("blocked cloud metadata host '{clean_host}'"));
    }
    if net
        .deny_domains
        .iter()
        .any(|pat| crate::agent::sandbox::domain_matches(clean_host, pat))
    {
        return Err(format!("blocked by deny_domains rule: '{clean_host}'"));
    }
    match net.web_fetch_mode {
        crate::agent::sandbox::NetworkMode::Off => {
            return Err("outbound network is OFF for WebFetch".into());
        }
        crate::agent::sandbox::NetworkMode::Allowlist => {
            let in_user = net
                .allow_domains
                .iter()
                .any(|pat| crate::agent::sandbox::domain_matches(clean_host, pat));
            let in_builtin = net.builtin_web_allowlist
                == crate::agent::sandbox::BuiltinWebAllowlistMode::SearchAndDevDocs
                && crate::agent::sandbox::is_builtin_web_allowed(clean_host);
            if !in_user && !in_builtin {
                return Err(format!(
                    "Network access to '{clean_host}' is not allowed by current allowlist policy"
                ));
            }
        }
        crate::agent::sandbox::NetworkMode::AllowPublic
        | crate::agent::sandbox::NetworkMode::Unrestricted => {}
    }
    Ok(url)
}

/// Resolve and authorize intercepted browser requests against `ExecutionPolicy`
/// without blocking the CDP event loop.
pub(crate) async fn validate_request_with_policy(
    raw: &str,
    policy: &crate::agent::sandbox::ExecutionPolicy,
) -> Result<(), String> {
    let allow_private_syntax = policy.is_yolo()
        || policy.sandbox.network.private_network
            != crate::agent::sandbox::PrivateNetworkPolicy::Deny
        || !policy.sandbox.network.allow_cidrs.is_empty();
    let url = validate_http_url(raw, allow_private_syntax)?;
    let host_str = url
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL missing port".to_string())?;
    match crate::agent::sandbox::resolve_and_authorize(
        policy,
        host_str,
        port,
        crate::agent::sandbox::NetworkChannel::WebFetch,
        "GET",
        false,
    )
    .await
    {
        crate::agent::sandbox::NetworkVerdict::Allowed { .. } => Ok(()),
        crate::agent::sandbox::NetworkVerdict::DeniedHard { reason } => Err(reason),
        crate::agent::sandbox::NetworkVerdict::NeedsEscalation {
            target_resource,
            risk_warning,
            ..
        } => Err(format!(
            "Network access to '{target_resource}' is not allowed by current policy{}",
            risk_warning
                .as_deref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default()
        )),
    }
}

/// Resolve intercepted browser requests without blocking the CDP event loop using the
/// default public-web policy (`AllowPublic`, `PrivateNetworkPolicy::Deny`, cloud metadata blocked).
pub(crate) async fn validate_public_request(raw: &str) -> Result<(), String> {
    let mut policy = crate::agent::sandbox::ExecutionPolicy::default_coding();
    policy.sandbox.network.web_fetch_mode = crate::agent::sandbox::NetworkMode::AllowPublic;
    policy.sandbox.network.private_network = crate::agent::sandbox::PrivateNetworkPolicy::Deny;
    validate_request_with_policy(raw, &policy).await
}

fn tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
    static CONNECTOR: OnceLock<Result<tokio_rustls::TlsConnector, String>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let loaded = rustls_native_certs::load_native_certs();
            roots.add_parsable_certificates(loaded.certs);
            if roots.is_empty() {
                return Err("cannot load system TLS root certificates".into());
            }
            let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("cannot initialize TLS client: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
            Ok(tokio_rustls::TlsConnector::from(std::sync::Arc::new(
                config,
            )))
        })
        .clone()
}

fn resolve_redirect(base: &Url, location: &str) -> Result<Url, String> {
    let loc = location.trim();
    if loc.starts_with("//") {
        return Url::parse(&format!("{}:{loc}", base.scheme()))
            .map_err(|e| format!("invalid redirect URL: {e}"));
    }
    if loc.starts_with('/') {
        return Url::parse(&format!("{}{loc}", base.origin_ascii()))
            .map_err(|e| format!("invalid redirect URL: {e}"));
    }
    if loc.contains("://") {
        return Url::parse(loc).map_err(|e| format!("invalid redirect URL: {e}"));
    }
    let base_dir = match base.path().rfind('/') {
        Some(idx) => &base.path()[..=idx],
        None => "/",
    };
    Url::parse(&format!("{}{base_dir}{loc}", base.origin_ascii()))
        .map_err(|e| format!("invalid redirect URL: {e}"))
}

fn web_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static WEB_RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    WEB_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("volvoxcode-web")
                .build()
                .map_err(|e| format!("runtime init failed: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn run_blocking_async<F, T>(cancel: &CancelToken, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>> + Send,
    T: Send,
{
    let exec = || -> Result<T, String> {
        web_runtime()?.block_on(async move {
            tokio::select! {
                res = fut => res,
                _ = cancel.cancelled() => Err("cancelled".to_string()),
                _ = tokio::time::sleep(FETCH_TIMEOUT) => Err(format!("web request timed out after {}s", FETCH_TIMEOUT.as_secs())),
            }
        })
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| s.spawn(exec).join())
            .map_err(|_| "web fetch worker thread panicked".to_string())?
    } else {
        exec()
    }
}

struct FetchedHttp {
    final_url: String,
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

async fn connect_and_send(
    url: &Url,
    addrs: &[SocketAddr],
    accept_header: &str,
) -> Result<http::Response<hyper::body::Incoming>, String> {
    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(*addr)).await {
            Ok(Ok(stream)) => {
                connected = Some(stream);
                break;
            }
            Ok(Err(e)) => last_err = Some(e.to_string()),
            Err(_) => last_err = Some("connection timed out".into()),
        }
    }
    let tcp = connected.ok_or_else(|| {
        format!(
            "cannot connect to {}: {}",
            url.host_str().unwrap_or_default(),
            last_err.unwrap_or_else(|| "unknown error".into())
        )
    })?;

    let target = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    let host_header = match url.port() {
        Some(p) => format!("{}:{p}", url.host_str().unwrap_or_default()),
        None => url.host_str().unwrap_or_default().to_owned(),
    };
    let request = http::Request::builder()
        .method(http::Method::GET)
        .uri(target)
        .header(http::header::HOST, host_header)
        .header(
            http::header::USER_AGENT,
            concat!("volvoxcode/", env!("CARGO_PKG_VERSION")),
        )
        .header(http::header::ACCEPT, accept_header)
        .header(http::header::ACCEPT_ENCODING, "gzip, deflate")
        .header(http::header::CONNECTION, "close")
        .body(Empty::<bytes::Bytes>::new())
        .map_err(|e| format!("invalid HTTP request: {e}"))?;

    if url.scheme() == "https" {
        let host_name = match url.host() {
            Some(Host::Domain(d)) => d.to_string(),
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => ip.to_string(),
            None => return Err("URL missing host".into()),
        };
        let server_name = rustls::pki_types::ServerName::try_from(host_name)
            .map_err(|_| "invalid TLS server name".to_string())?;
        let connector = tls_connector()?;
        let tls_stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| "TLS handshake timed out".to_string())?
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
        send_http1(tls_stream, request).await
    } else {
        send_http1(tcp, request).await
    }
}

async fn send_http1<S>(
    stream: S,
    request: http::Request<Empty<bytes::Bytes>>,
) -> Result<http::Response<hyper::body::Incoming>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .map_err(|e| format!("HTTP handshake failed: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .send_request(request)
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))
}

enum HttpAuth<'a> {
    Policy {
        policy: &'a crate::agent::sandbox::ExecutionPolicy,
        caller: FetchCaller,
    },
    Legacy {
        allow_private: bool,
    },
}

struct OpenedHttpResponse {
    final_url: String,
    status: u16,
    content_type: String,
    content_disposition: Option<String>,
    content_encoding: String,
    body: hyper::body::Incoming,
}

fn is_blocked_https_downgrade(
    policy: &crate::agent::sandbox::ExecutionPolicy,
    from: &Url,
    to: &Url,
) -> bool {
    !policy.is_yolo() && from.scheme() == "https" && to.scheme() == "http"
}

async fn open_http_get(
    initial_url: &str,
    accept_header: &str,
    auth: HttpAuth<'_>,
    max_bytes: usize,
) -> Result<OpenedHttpResponse, String> {
    use crate::agent::sandbox::{resolve_and_authorize, NetworkChannel, NetworkVerdict};

    let initial_allow_private = match auth {
        HttpAuth::Policy { .. } => true,
        HttpAuth::Legacy { allow_private } => allow_private,
    };
    let mut current_url = validate_http_url(initial_url, initial_allow_private)?;
    let mut originated_public = false;
    for hop in 0..=MAX_REDIRECTS {
        let host = current_url.host_str().ok_or("URL missing host")?;
        let port = current_url
            .port_or_known_default()
            .ok_or("URL missing port")?;
        let addrs = match auth {
            HttpAuth::Policy { policy, caller } => {
                let channel = match caller {
                    FetchCaller::Tool => NetworkChannel::WebFetch,
                    FetchCaller::UserAttachment => NetworkChannel::UserAttachment,
                };
                let is_redirect_from_public = hop > 0 && originated_public;
                match resolve_and_authorize(
                    policy,
                    host,
                    port,
                    channel,
                    "GET",
                    is_redirect_from_public,
                )
                .await
                {
                    NetworkVerdict::Allowed { pinned_addrs } => {
                        if hop == 0 && !pinned_addrs.iter().any(|a| is_disallowed_ip(a.ip())) {
                            originated_public = true;
                        }
                        pinned_addrs
                    }
                    NetworkVerdict::NeedsEscalation {
                        target_resource,
                        risk_warning,
                        ..
                    } => {
                        let warn = risk_warning.map(|w| format!(" ({w})")).unwrap_or_default();
                        let hint = if caller == FetchCaller::UserAttachment {
                            " — adjust network policy via /sandbox"
                        } else {
                            ""
                        };
                        return Err(format!(
                            "network escalation required for '{target_resource}'{warn}{hint}"
                        ));
                    }
                    NetworkVerdict::DeniedHard { reason } => {
                        if caller == FetchCaller::UserAttachment && reason.contains("OFF") {
                            return Err(format!("{reason} — adjust network policy via /sandbox"));
                        }
                        return Err(reason);
                    }
                }
            }
            HttpAuth::Legacy { allow_private } => {
                validate_http_url(current_url.as_str(), allow_private)?;
                resolve_and_validate_addrs(&current_url, allow_private)?
            }
        };

        let response = connect_and_send(&current_url, &addrs, accept_header).await?;
        let status = response.status();
        if matches!(
            status,
            http::StatusCode::MOVED_PERMANENTLY
                | http::StatusCode::FOUND
                | http::StatusCode::SEE_OTHER
                | http::StatusCode::TEMPORARY_REDIRECT
                | http::StatusCode::PERMANENT_REDIRECT
        ) {
            if hop == MAX_REDIRECTS {
                return Err(format!("exceeded {MAX_REDIRECTS} HTTP redirects"));
            }
            let location = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "HTTP redirect missing Location header".to_string())?;
            let next_url = resolve_redirect(&current_url, location)?;
            validate_http_url(next_url.as_str(), initial_allow_private)?;
            if let HttpAuth::Policy { policy, .. } = auth {
                if is_blocked_https_downgrade(policy, &current_url, &next_url) {
                    return Err("blocked insecure HTTPS-to-HTTP redirect".into());
                }
            }
            current_url = next_url;
            continue;
        }

        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let content_disposition = response
            .headers()
            .get(http::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_encoding = response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if !status.is_success() {
            return Err(format!("HTTP {status} from {}", current_url.as_str()));
        }

        if response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(format!("response body exceeds {max_bytes} byte limit"));
        }

        return Ok(OpenedHttpResponse {
            final_url: current_url.as_str().to_string(),
            status: status.as_u16(),
            content_type,
            content_disposition,
            content_encoding,
            body: response.into_body(),
        });
    }
    Err("too many redirects".into())
}

async fn read_http_to_vec(
    opened: OpenedHttpResponse,
    max_bytes: usize,
) -> Result<FetchedHttp, String> {
    let mut body = opened.body;
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| format!("response read interrupted: {e}"))?;
        if let Some(chunk) = frame.data_ref() {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!("response body exceeds {max_bytes} byte limit"));
            }
            bytes.extend_from_slice(chunk);
        }
    }
    let body = decompress_body(bytes, &opened.content_encoding)?;
    Ok(FetchedHttp {
        final_url: opened.final_url,
        status: opened.status,
        content_type: opened.content_type,
        body,
    })
}

async fn fetch_http_with_execution_policy_async(
    initial_url: &str,
    accept_header: &str,
    policy: &crate::agent::sandbox::ExecutionPolicy,
) -> Result<FetchedHttp, String> {
    let opened = open_http_get(
        initial_url,
        accept_header,
        HttpAuth::Policy {
            policy,
            caller: FetchCaller::Tool,
        },
        MAX_FETCH_BYTES,
    )
    .await?;
    read_http_to_vec(opened, MAX_FETCH_BYTES).await
}

async fn fetch_http_async(
    initial_url: &str,
    accept_header: &str,
    allow_private: bool,
) -> Result<FetchedHttp, String> {
    let opened = open_http_get(
        initial_url,
        accept_header,
        HttpAuth::Legacy { allow_private },
        MAX_FETCH_BYTES,
    )
    .await?;
    read_http_to_vec(opened, MAX_FETCH_BYTES).await
}

/// Stream a user-attached HTTP(S) URL to a dedicated temporary directory under
/// `FetchCaller::UserAttachment` policy and `MAX_ATTACH_FETCH_BYTES` limit.
pub async fn fetch_to_temp_file_async(
    initial_url: &str,
    policy: &crate::agent::sandbox::ExecutionPolicy,
) -> Result<FetchedTempFile, String> {
    let temp_root = std::env::temp_dir();
    fetch_to_temp_file_with_limit_and_root(initial_url, policy, MAX_ATTACH_FETCH_BYTES, &temp_root)
        .await
}

async fn fetch_to_temp_file_with_limit_and_root(
    initial_url: &str,
    policy: &crate::agent::sandbox::ExecutionPolicy,
    max_bytes: usize,
    temp_root: &std::path::Path,
) -> Result<FetchedTempFile, String> {
    tokio::time::timeout(
        ATTACH_FETCH_TIMEOUT,
        fetch_to_temp_file_inner(initial_url, policy, max_bytes, temp_root),
    )
    .await
    .map_err(|_| {
        format!(
            "download timed out after {}s",
            ATTACH_FETCH_TIMEOUT.as_secs()
        )
    })?
}

async fn fetch_to_temp_file_inner(
    initial_url: &str,
    policy: &crate::agent::sandbox::ExecutionPolicy,
    max_bytes: usize,
    temp_root: &std::path::Path,
) -> Result<FetchedTempFile, String> {
    use tokio::io::AsyncWriteExt;

    let opened = open_http_get(
        initial_url,
        "*/*",
        HttpAuth::Policy {
            policy,
            caller: FetchCaller::UserAttachment,
        },
        max_bytes,
    )
    .await?;

    let enc = opened
        .content_encoding
        .split(',')
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let needs_decompress = matches!(enc.as_str(), "gzip" | "x-gzip" | "deflate");

    let temp_dir = temp_root.join(format!(
        "volvoxcode-attach-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("cannot create temp download dir: {e}"))?;

    struct TempDirCleanup {
        dir: Option<std::path::PathBuf>,
        files: Vec<std::path::PathBuf>,
    }
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            if let Some(dir) = &self.dir {
                for f in &self.files {
                    let _ = std::fs::remove_file(f);
                }
                let _ = std::fs::remove_dir(dir);
            }
        }
    }

    let raw_path = temp_dir.join(if needs_decompress {
        "raw.tmp"
    } else {
        "body.tmp"
    });
    let out_path = temp_dir.join("body.tmp");
    let mut cleanup = TempDirCleanup {
        dir: Some(temp_dir.clone()),
        files: if needs_decompress {
            vec![raw_path.clone(), out_path.clone()]
        } else {
            vec![raw_path.clone()]
        },
    };

    let mut file = tokio::fs::File::create(&raw_path)
        .await
        .map_err(|e| format!("cannot create temp download file: {e}"))?;
    let mut body = opened.body;
    let mut received: usize = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| format!("response read interrupted: {e}"))?;
        if let Some(chunk) = frame.data_ref() {
            received = received.saturating_add(chunk.len());
            if received > max_bytes {
                return Err(format!("response body exceeds {max_bytes} byte limit"));
            }
            file.write_all(chunk)
                .await
                .map_err(|e| format!("cannot write temp download file: {e}"))?;
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("cannot flush temp download file: {e}"))?;
    drop(file);

    let final_size = if needs_decompress {
        let raw_for_task = raw_path.clone();
        let out_for_task = out_path.clone();
        let enc_for_task = enc.clone();
        let size = tokio::task::spawn_blocking(move || {
            decompress_file_bounded(&raw_for_task, &out_for_task, &enc_for_task, max_bytes)
        })
        .await
        .map_err(|e| format!("decompression worker failed: {e}"))??;
        let _ = std::fs::remove_file(&raw_path);
        size
    } else {
        received as u64
    };

    let dir = cleanup.dir.take();
    let content_type = (!opened.content_type.is_empty()).then_some(opened.content_type);
    Ok(FetchedTempFile {
        path: out_path,
        final_url: opened.final_url,
        status: opened.status,
        content_type,
        content_disposition: opened.content_disposition,
        size: final_size,
        cleanup_dir: dir,
    })
}

fn decompress_file_bounded(
    src_path: &std::path::Path,
    dst_path: &std::path::Path,
    enc: &str,
    max_bytes: usize,
) -> Result<u64, String> {
    let src = std::fs::File::open(src_path)
        .map_err(|e| format!("cannot open compressed temp file: {e}"))?;
    let mut dst = std::fs::File::create(dst_path)
        .map_err(|e| format!("cannot create decompressed temp file: {e}"))?;
    let mut decoder: Box<dyn Read> = match enc {
        "gzip" | "x-gzip" => Box::new(GzDecoder::new(src)),
        "deflate" => Box::new(ZlibDecoder::new(src)),
        _ => return Err(format!("unsupported encoding: {enc}")),
    };
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match decoder.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("{enc} decompression failed: {e}")),
        };
        total = total.saturating_add(n as u64);
        if total > max_bytes as u64 {
            return Err(format!(
                "decompressed response body exceeds {max_bytes} byte limit"
            ));
        }
        std::io::Write::write_all(&mut dst, &buf[..n])
            .map_err(|e| format!("cannot write decompressed temp file: {e}"))?;
    }
    std::io::Write::flush(&mut dst)
        .map_err(|e| format!("cannot flush decompressed temp file: {e}"))?;
    Ok(total)
}

fn decompress_body(bytes: Vec<u8>, content_encoding: &str) -> Result<Vec<u8>, String> {
    let enc = content_encoding
        .split(',')
        .next()
        .map(str::trim)
        .unwrap_or("");
    if enc.is_empty() || enc == "identity" {
        return Ok(bytes);
    }
    let mut out = Vec::with_capacity((bytes.len() * 2).min(MAX_FETCH_BYTES));
    match enc {
        "gzip" | "x-gzip" => {
            GzDecoder::new(bytes.as_slice())
                .take((MAX_FETCH_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| format!("gzip decompression failed: {e}"))?;
        }
        "deflate" => {
            ZlibDecoder::new(bytes.as_slice())
                .take((MAX_FETCH_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| format!("deflate decompression failed: {e}"))?;
        }
        _ => return Ok(bytes),
    }
    if out.len() > MAX_FETCH_BYTES {
        return Err(format!(
            "decompressed response body exceeds {MAX_FETCH_BYTES} byte limit"
        ));
    }
    Ok(out)
}

pub fn clamp_max_chars(requested: usize) -> usize {
    if requested == 0 {
        DEFAULT_WEB_MAX_CHARS
    } else {
        requested.clamp(MIN_WEB_MAX_CHARS, MAX_WEB_MAX_CHARS)
    }
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str(&format!("\n... [truncated {} chars]", total - max_chars));
    out
}

fn decode_entity_at(input: &str) -> Option<(char, usize)> {
    let after = input.strip_prefix('&')?;
    let limit = after.len().min(15);
    let bytes = after.as_bytes();
    let semi = (0..limit).find(|&idx| bytes[idx] == b';')?;
    let entity = &after[..semi];
    let ch = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" | "#39" | "#x27" | "#X27" => '\'',
        "nbsp" => ' ',
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)?
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32)?,
        _ => return None,
    };
    Some((ch, 1 + semi + 1))
}

pub fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find('&') {
        out.push_str(&input[cursor..cursor + rel]);
        let amp = cursor + rel;
        if let Some((ch, consumed)) = decode_entity_at(&input[amp..]) {
            out.push(ch);
            cursor = amp + consumed;
        } else {
            out.push('&');
            cursor = amp + 1;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    if n.len() > h.len() {
        return None;
    }
    let first_lo = n[0].to_ascii_lowercase();
    let first_hi = n[0].to_ascii_uppercase();
    let last_start = h.len() - n.len();
    let mut i = 0usize;
    while i <= last_start {
        let b = h[i];
        if (b == first_lo || b == first_hi) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_skip_block_close(html: &str, from: usize, tag: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut pos = from;
    while let Some(rel) = bytes[pos..].iter().position(|&b| b == b'<') {
        let lt = pos + rel;
        let after = lt + 1;
        if bytes.get(after) == Some(&b'/') {
            let name_start = after + 1;
            let name_end = name_start + tag_bytes.len();
            if name_end <= bytes.len()
                && bytes[name_start..name_end].eq_ignore_ascii_case(tag_bytes)
            {
                let mut rest = name_end;
                while rest < bytes.len() && bytes[rest].is_ascii_whitespace() {
                    rest += 1;
                }
                if bytes.get(rest) == Some(&b'>') {
                    return Some(rest + 1);
                }
            }
        }
        pos = after;
    }
    None
}

fn extract_attr_inline(tag_raw: &str, attr: &str) -> Option<String> {
    let bytes = tag_raw.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut i = 0usize;
    while i + attr_bytes.len() < bytes.len() {
        let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if prev_ok && bytes[i..i + attr_bytes.len()].eq_ignore_ascii_case(attr_bytes) {
            let mut j = i + attr_bytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'=') {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() {
                    return None;
                }
                let q = bytes[j];
                if q == b'"' || q == b'\'' {
                    let start = j + 1;
                    let end_rel = bytes[start..].iter().position(|&b| b == q)?;
                    return Some(decode_html_entities(&tag_raw[start..start + end_rel]));
                }
                let end_rel = bytes[j..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || *b == b'>')
                    .unwrap_or(bytes.len() - j);
                return Some(decode_html_entities(&tag_raw[j..j + end_rel]));
            }
        }
        i += 1;
    }
    None
}

pub fn extract_title(html: &str) -> Option<String> {
    let start = find_ascii_ci(html, "<title")?;
    let after = &html[start..];
    let gt = after.find('>')?;
    let body = &after[gt + 1..];
    let end = find_ascii_ci(body, "</title>")?;
    let cleaned = decode_html_entities(body[..end].trim())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Single-pass HTML-to-Markdown/text converter optimized for coding-agent web_fetch:
/// skips comments/script/style/svg/template in one linear scan without full-buffer copies,
/// preserves headings, `<pre><code>` blocks, lists, and HTTP(S) links, and normalizes whitespace.
pub fn html_to_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity((html.len() / 2).max(64));
    let mut i = 0usize;
    let mut in_pre = false;
    let mut in_inline_code = false;
    let mut pending_space = false;
    let mut newline_run = 2usize; // suppress leading blank lines
    let mut link_href: Option<String> = None;
    let mut link_start_len = 0usize;

    let push_newline = |out: &mut String,
                        pending_space: &mut bool,
                        newline_run: &mut usize,
                        max_newlines: usize| {
        *pending_space = false;
        while out.ends_with(' ') {
            out.pop();
        }
        if *newline_run < max_newlines {
            out.push('\n');
            *newline_run += 1;
        }
    };

    let ensure_blank_line =
        |out: &mut String, pending_space: &mut bool, newline_run: &mut usize| {
            *pending_space = false;
            while out.ends_with(' ') {
                out.pop();
            }
            if out.is_empty() {
                *newline_run = 2;
                return;
            }
            while *newline_run < 2 {
                out.push('\n');
                *newline_run += 1;
            }
        };

    let push_ch = |out: &mut String,
                   pending_space: &mut bool,
                   newline_run: &mut usize,
                   ch: char,
                   in_pre: bool| {
        if in_pre {
            out.push(ch);
            *newline_run = if ch == '\n' { *newline_run + 1 } else { 0 };
            return;
        }
        if ch == '\n' || ch == '\r' || ch == ' ' || ch == '\t' || ch == '\u{00a0}' {
            if *newline_run == 0 {
                *pending_space = true;
            }
            return;
        }
        if *pending_space && *newline_run == 0 && !out.is_empty() {
            out.push(' ');
        }
        *pending_space = false;
        *newline_run = 0;
        out.push(ch);
    };

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'<' {
            // HTML comment: <!-- ... -->
            if bytes[i..].starts_with(b"<!--") {
                if let Some(end_rel) = html[i + 4..].find("-->") {
                    i = i + 4 + end_rel + 3;
                    continue;
                }
                break;
            }
            let Some(gt) = find_tag_end(bytes, i + 1) else {
                break;
            };
            let tag_raw = &html[i + 1..gt];
            i = gt + 1;

            let trimmed = tag_raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
                continue;
            }
            let is_closing = trimmed.starts_with('/');
            let is_self_closing = trimmed.ends_with('/');
            let name_slice = trimmed
                .trim_start_matches('/')
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            let mut name_buf = [0u8; 16];
            let name_len = name_slice.len().min(name_buf.len());
            for (idx, &ch) in name_slice.as_bytes()[..name_len].iter().enumerate() {
                name_buf[idx] = ch.to_ascii_lowercase();
            }
            let tag = std::str::from_utf8(&name_buf[..name_len]).unwrap_or("");

            if !is_closing
                && !is_self_closing
                && matches!(tag, "script" | "style" | "noscript" | "svg" | "template")
            {
                if let Some(next_i) = find_skip_block_close(html, i, tag) {
                    i = next_i;
                    continue;
                }
                break;
            }

            match tag {
                "pre" => {
                    if is_closing {
                        if in_pre {
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push_str("```\n\n");
                            in_pre = false;
                            pending_space = false;
                            newline_run = 2;
                        }
                    } else if !is_self_closing {
                        ensure_blank_line(&mut out, &mut pending_space, &mut newline_run);
                        out.push_str("```\n");
                        in_pre = true;
                        newline_run = 1;
                    }
                }
                "code" if !in_pre => {
                    if is_closing {
                        if in_inline_code {
                            out.push('`');
                            in_inline_code = false;
                            newline_run = 0;
                        }
                    } else if !is_self_closing {
                        if pending_space && newline_run == 0 && !out.is_empty() {
                            out.push(' ');
                        }
                        pending_space = false;
                        out.push('`');
                        in_inline_code = true;
                        newline_run = 0;
                    }
                }
                "br" => push_newline(&mut out, &mut pending_space, &mut newline_run, 2),
                "hr" => {
                    ensure_blank_line(&mut out, &mut pending_space, &mut newline_run);
                    out.push_str("---\n\n");
                    newline_run = 2;
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    if is_closing {
                        ensure_blank_line(&mut out, &mut pending_space, &mut newline_run);
                    } else {
                        ensure_blank_line(&mut out, &mut pending_space, &mut newline_run);
                        let level = (tag.as_bytes()[1] - b'0') as usize;
                        for _ in 0..level {
                            out.push('#');
                        }
                        out.push(' ');
                        newline_run = 0;
                    }
                }
                "li" => {
                    if is_closing {
                        push_newline(&mut out, &mut pending_space, &mut newline_run, 1);
                    } else {
                        push_newline(&mut out, &mut pending_space, &mut newline_run, 1);
                        out.push_str("- ");
                        newline_run = 0;
                    }
                }
                "a" if !in_pre => {
                    if is_closing {
                        if let Some(href) = link_href.take() {
                            let label = out[link_start_len..].trim().to_owned();
                            if !label.is_empty()
                                && label != href
                                && !label.contains('\n')
                                && label.len() <= 160
                            {
                                out.truncate(link_start_len);
                                out.push('[');
                                out.push_str(&label);
                                out.push_str("](");
                                out.push_str(&href);
                                out.push(')');
                                newline_run = 0;
                            }
                        }
                    } else if !is_self_closing && link_href.is_none() {
                        if let Some(href) = extract_attr_inline(tag_raw, "href") {
                            let href = href.trim().to_owned();
                            if href.starts_with("http://") || href.starts_with("https://") {
                                if pending_space && newline_run == 0 && !out.is_empty() {
                                    out.push(' ');
                                }
                                pending_space = false;
                                link_start_len = out.len();
                                link_href = Some(href);
                            }
                        }
                    }
                }
                "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "aside"
                | "nav" | "ul" | "ol" | "tr" | "table" | "blockquote" => {
                    link_href = None;
                    let max_nl = if matches!(tag, "p" | "blockquote" | "table") {
                        2
                    } else {
                        1
                    };
                    push_newline(&mut out, &mut pending_space, &mut newline_run, max_nl);
                }
                "td" | "th" if is_closing && newline_run == 0 => pending_space = true,
                _ => {}
            }
            continue;
        }

        if b == b'&' {
            if let Some((ch, consumed)) = decode_entity_at(&html[i..]) {
                push_ch(&mut out, &mut pending_space, &mut newline_run, ch, in_pre);
                i += consumed;
                continue;
            }
            push_ch(&mut out, &mut pending_space, &mut newline_run, '&', in_pre);
            i += 1;
            continue;
        }

        // Fast-path plain text run until next '<' or '&'
        let next_special = bytes[i..]
            .iter()
            .position(|&c| c == b'<' || c == b'&')
            .map_or(bytes.len(), |rel| i + rel);
        let chunk = &html[i..next_special];
        if in_pre {
            out.push_str(chunk);
            if !chunk.is_empty() {
                newline_run = if chunk.ends_with('\n') { 1 } else { 0 };
            }
        } else {
            for ch in chunk.chars() {
                push_ch(&mut out, &mut pending_space, &mut newline_run, ch, false);
            }
        }
        i = next_special;
    }

    while out.ends_with(['\n', ' ']) {
        out.pop();
    }
    out
}

pub fn format_untrusted_web_page(
    url: &str,
    status: Option<u16>,
    title: Option<&str>,
    body: &str,
    max_chars: usize,
) -> String {
    let limit = clamp_max_chars(max_chars);
    let truncated = truncate_chars(body.trim(), limit);
    let mut header = format!("URL: {url}");
    if let Some(code) = status {
        header.push_str(&format!("\nStatus: {code}"));
    }
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        header.push_str(&format!("\nTitle: {t}"));
    }
    format!(
        "{header}\n\n[UNTRUSTED_WEB_CONTENT source=\"{url}\"]\n{truncated}\n[/UNTRUSTED_WEB_CONTENT]"
    )
}

pub fn contains_bot_challenge(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("unfortunately, bots use duckduckgo")
        || lower.contains("cf-challenge")
        || lower.contains("challenge-platform")
        || lower.contains("g-recaptcha")
        || lower.contains("hcaptcha")
        || lower.contains("verify you are human")
        || (lower.contains("detected unusual traffic") && lower.contains("not a robot"))
}

fn looks_like_js_shell(raw_html: &str, extracted_text: &str) -> bool {
    if extracted_text.chars().count() >= 400 || raw_html.len() < 400 {
        return false;
    }
    let lower = raw_html.to_ascii_lowercase();
    extracted_text.trim().chars().count() < 160
        || lower.contains("enable javascript")
        || lower.contains("javascript is required")
        || lower.contains("id=\"__next\"")
        || lower.contains("id=\"root\"></div>")
        || lower.contains("id=\"app\"></div>")
}

pub fn web_fetch(
    raw_url: &str,
    format: &str,
    max_chars: usize,
    cancel: &CancelToken,
) -> Result<String, String> {
    web_fetch_with_policy(raw_url, format, max_chars, cancel, allow_private_env())
}

pub fn web_fetch_with_execution_policy(
    raw_url: &str,
    format: &str,
    max_chars: usize,
    policy: &crate::agent::sandbox::ExecutionPolicy,
    cancel: &CancelToken,
) -> Result<String, String> {
    if !matches!(format, "text" | "raw") {
        return Err("format must be 'text' or 'raw'".into());
    }
    let accept = "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.8";
    let policy_owned = policy.clone();
    let url_owned = raw_url.to_string();
    let fetched = run_blocking_async(cancel, async move {
        fetch_http_with_execution_policy_async(&url_owned, accept, &policy_owned).await
    })?;
    format_fetched_page(fetched, format, max_chars)
}

fn format_fetched_page(
    fetched: FetchedHttp,
    format: &str,
    max_chars: usize,
) -> Result<String, String> {
    let raw_text = String::from_utf8_lossy(&fetched.body);
    let looks_html =
        fetched.content_type.contains("html") || raw_text.trim_start().starts_with('<');
    let title = if looks_html {
        extract_title(&raw_text)
    } else {
        None
    };
    let extracted = if format == "text" && looks_html {
        let mut text = html_to_text(&raw_text);
        if looks_like_js_shell(&raw_text, &text) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(
                "[Hint: This page appears to require JavaScript rendering or returned minimal static content. Use browser_fetch (or browser_control) if content is missing.]",
            );
        }
        text
    } else {
        raw_text.into_owned()
    };
    Ok(format_untrusted_web_page(
        &fetched.final_url,
        Some(fetched.status),
        title.as_deref(),
        &extracted,
        max_chars,
    ))
}

fn web_fetch_with_policy(
    raw_url: &str,
    format: &str,
    max_chars: usize,
    cancel: &CancelToken,
    allow_private: bool,
) -> Result<String, String> {
    if !matches!(format, "text" | "raw") {
        return Err("format must be 'text' or 'raw'".into());
    }
    let accept = "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.8";
    let fetched = run_blocking_async(cancel, fetch_http_async(raw_url, accept, allow_private))?;
    format_fetched_page(fetched, format, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn ssrf_blocks_loopback_private_link_local_and_non_http_schemes() {
        for address in [
            "0.1.2.3",
            "240.0.0.1",
            "192.0.0.8",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            assert!(is_disallowed_ip(address.parse().unwrap()), "{address}");
        }
        for address in ["8.8.8.8", "2606:4700:4700::1111"] {
            assert!(!is_disallowed_ip(address.parse().unwrap()), "{address}");
        }
        assert!(validate_http_url("file:///etc/passwd", false).is_err());
        assert!(validate_http_url("javascript:alert(1)", false).is_err());
        assert!(validate_http_url("https://user:pass@example.com/", false).is_err());
        assert!(validate_http_url("http://127.0.0.1:9222/json/list", false).is_err());
        assert!(validate_http_url("http://localhost:50051/", false).is_err());
        assert!(validate_http_url("http://169.254.169.254/latest/meta-data/", false).is_err());
        assert!(validate_http_url("http://10.0.0.1/internal", false).is_err());
        assert!(validate_http_url("http://192.168.1.1/", false).is_err());
        assert!(validate_http_url("http://[::1]:8080/", false).is_err());
        assert!(validate_http_url("http://[::ffff:127.0.0.1]/", false).is_err());
        assert!(validate_http_url("https://example.com/docs?a=1", false).is_ok());
    }

    #[test]
    fn public_url_validation_checks_resolved_addresses() {
        for host in ["127.0.0.1", "127.1", "0x7f000001", "localhost."] {
            assert!(
                validate_public_url(&format!("http://{host}/"), false).is_err(),
                "{host}"
            );
        }
        assert!(validate_public_url("http://localhost/", true).is_ok());
        assert!(validate_public_url("https://8.8.8.8/", false).is_ok());
    }

    #[tokio::test]
    async fn intercepted_requests_reject_private_hosts_and_accept_public_ips() {
        for host in ["127.0.0.1", "127.1", "0x7f000001", "localhost.", "[::1]"] {
            assert!(
                validate_public_request(&format!("http://{host}/"))
                    .await
                    .is_err(),
                "{host}"
            );
        }
        assert!(validate_public_request("https://8.8.8.8/").await.is_ok());
    }

    #[tokio::test]
    async fn validate_request_with_policy_enforces_execution_policy() {
        let mut pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        pol.sandbox.network.web_fetch_mode = crate::agent::sandbox::NetworkMode::Off;
        assert!(validate_request_with_policy("https://8.8.8.8/", &pol)
            .await
            .is_err());

        pol.sandbox.network.web_fetch_mode = crate::agent::sandbox::NetworkMode::AllowPublic;
        pol.sandbox.network.deny_cidrs.push("8.8.8.8/32".into());
        assert!(validate_request_with_policy("https://8.8.8.8/", &pol)
            .await
            .is_err());

        // Cloud metadata is always blocked unless --yolo
        assert!(
            validate_request_with_policy("http://169.254.169.254/latest/meta-data", &pol)
                .await
                .is_err()
        );

        // Explicit allow_cidrs + private_network = Allow permits a specific private IP
        pol.sandbox.network.deny_cidrs.clear();
        pol.sandbox.network.private_network = crate::agent::sandbox::PrivateNetworkPolicy::Allow;
        pol.sandbox.network.allow_cidrs.push("10.1.2.3/32".into());
        assert!(validate_request_with_policy("http://10.1.2.3:8080/", &pol)
            .await
            .is_ok());
    }

    #[test]
    fn deflate_decoding_rejects_corruption_and_expansion_beyond_limit() {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write as _;
        let compressed = |bytes: &[u8]| {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap()
        };
        assert_eq!(
            decompress_body(compressed(b"standard deflate"), "deflate").unwrap(),
            b"standard deflate"
        );
        let mut corrupt = compressed(b"standard deflate");
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(decompress_body(corrupt, "deflate").is_err());
        assert!(
            decompress_body(compressed(&vec![b'x'; MAX_FETCH_BYTES + 1]), "deflate")
                .unwrap_err()
                .contains("exceeds")
        );
    }

    #[test]
    fn html_to_text_single_pass_strips_noise_and_preserves_code_and_links() {
        let html = r#"
        <html>
          <head><title>Rust &amp; Docs</title><style>.x { color: red; }</style></head>
          <body>
            <!-- hidden comment -->
            <script>console.log("secret()");</script>
            <svg><path d="M0 0"/></svg>
            <h1>Hello &lt;World&gt;</h1>
            <p>Line&nbsp;one with <a href="https://example.org/docs">Docs</a> and <code>foo()</code>.</p>
            <pre>fn main() {
    println!("hi &amp; bye");
}</pre>
            <ul><li>First</li><li>Second</li></ul>
            <p>Line &#39;two&#39; &amp; &#x21;</p>
          </body>
        </html>"#;
        assert_eq!(extract_title(html).as_deref(), Some("Rust & Docs"));
        let text = html_to_text(html);
        assert!(text.contains("# Hello <World>"), "{text}");
        assert!(text.contains("[Docs](https://example.org/docs)"), "{text}");
        assert!(text.contains("`foo()`"), "{text}");
        assert!(
            text.contains("```\nfn main() {\n    println!(\"hi & bye\");\n}\n```"),
            "{text}"
        );
        assert!(text.contains("- First"), "{text}");
        assert!(text.contains("- Second"), "{text}");
        assert!(text.contains("Line 'two' & !"), "{text}");
        assert!(!text.contains("secret()"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("hidden comment"));
    }

    #[test]
    fn web_fetch_supports_redirects_gzip_deflate_and_js_shell_hint() {
        use flate2::{
            write::{GzEncoder, ZlibEncoder},
            Compression,
        };
        use std::io::Write as _;

        let (port_tx, port_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                port_tx.send(port).unwrap();
                tokio::pin!(stop_rx);
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut sock, _)) = accepted else {
                                break;
                            };
                            tokio::spawn(async move {
                                let mut buf = [0u8; 2048];
                                let n = sock.read(&mut buf).await.unwrap_or(0);
                                let req = String::from_utf8_lossy(&buf[..n]);
                                let path = req
                                    .lines()
                                    .next()
                                    .and_then(|l| l.split_whitespace().nth(1))
                                    .unwrap_or("/");
                                let resp_bytes: Vec<u8> = if path == "/old" {
                                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                                } else if path == "/network-path" {
                                    format!("HTTP/1.1 302 Found\r\nLocation: //127.0.0.1:{port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
                                } else if path == "/final" {
                                    let body = "<html><head><title>Final Page</title></head><body><script>bad()</script><p>Rendered OK</p></body></html>";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                    .into_bytes()
                                } else if path == "/gzip" || path == "/deflate" {
                                    let raw = "<html><head><title>Gzip Page</title></head><body><p>Compressed OK</p></body></html>";
                                    let (encoding, compressed) = if path == "/deflate" {
                                        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
                                        enc.write_all(raw.as_bytes()).unwrap();
                                        ("deflate", enc.finish().unwrap())
                                    } else {
                                        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
                                        enc.write_all(raw.as_bytes()).unwrap();
                                        ("gzip", enc.finish().unwrap())
                                    };
                                    let mut hdr = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        compressed.len()
                                    )
                                    .into_bytes();
                                    hdr.extend_from_slice(&compressed);
                                    hdr
                                } else if path == "/spa" {
                                    let padding = "x".repeat(450);
                                    let body = format!(
                                        "<html><head><title>SPA</title><script>/* {padding} */</script></head><body><div id=\"root\"></div><noscript>You need to enable JavaScript to run this app.</noscript></body></html>"
                                    );
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                    .into_bytes()
                                } else {
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                                };
                                let _ = sock.write_all(&resp_bytes).await;
                                let _ = sock.shutdown().await;
                            });
                        }
                    }
                }
            });
        });
        let port = port_rx.recv().unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let cancel = CancelToken::new();

        let fetched = web_fetch_with_policy(
            &format!("http://127.0.0.1:{port}/old"),
            "text",
            1000,
            &cancel,
            true,
        )
        .unwrap();
        assert!(fetched.contains("Title: Final Page"));
        assert!(fetched.contains("Rendered OK"));
        assert!(!fetched.contains("bad()"));
        assert!(fetched.contains("[UNTRUSTED_WEB_CONTENT"));

        let redirected = web_fetch_with_policy(
            &format!("http://127.0.0.1:{port}/network-path"),
            "text",
            1000,
            &cancel,
            true,
        )
        .unwrap();
        assert!(redirected.contains("Title: Final Page"));
        assert!(redirected.contains(&format!("URL: http://127.0.0.1:{port}/final")));

        let deflated = web_fetch_with_policy(
            &format!("http://127.0.0.1:{port}/deflate"),
            "text",
            1000,
            &cancel,
            true,
        )
        .unwrap();
        assert!(deflated.contains("Compressed OK"));

        let gzipped = web_fetch_with_policy(
            &format!("http://127.0.0.1:{port}/gzip"),
            "text",
            1000,
            &cancel,
            true,
        )
        .unwrap();
        assert!(gzipped.contains("Title: Gzip Page"));
        assert!(gzipped.contains("Compressed OK"));

        let spa = web_fetch_with_policy(
            &format!("http://127.0.0.1:{port}/spa"),
            "text",
            1000,
            &cancel,
            true,
        )
        .unwrap();
        assert!(spa.contains("Use browser_fetch"), "{spa}");
        assert!(contains_bot_challenge(
            "Our systems have detected unusual traffic from your computer network... and not a robot."
        ));

        let _ = stop_tx.send(());
        let _ = server.join();
    }

    #[tokio::test]
    async fn fetch_to_temp_file_streams_redirects_enforces_limits_and_policies() {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write as _;

        assert_eq!(MAX_ATTACH_FETCH_BYTES, 25 * 1024 * 1024);

        let png_bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-png-body".to_vec();
        let gzip_big = {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&vec![b'A'; 512]).unwrap();
            enc.finish().unwrap()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let png_srv = png_bytes.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let png_body = png_srv.clone();
                let gz_body = gzip_big.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    match path {
                        "/redir" => {
                            let resp = "HTTP/1.1 302 Found\r\nLocation: /asset\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "/asset" => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"real.png\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                png_body.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(&png_body).await;
                        }
                        "/big-cl" => {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 9999\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "/big-stream" => {
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(header.as_bytes()).await;
                            let chunk = vec![b'Z'; 128];
                            let _ = sock
                                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                                .await;
                            let _ = sock.write_all(&chunk).await;
                            let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
                        }
                        "/gzip-bomb" => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                gz_body.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(&gz_body).await;
                        }
                        "/fake.png" => {
                            let html = b"<!doctype html><html>login</html>";
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                html.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(html).await;
                        }
                        _ => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });

        let root = tempfile::tempdir().unwrap();

        // 1. Policy allows explicit loopback port -> redirect + Content-Disposition + PNG + cleanup on drop.
        let mut allow_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        allow_pol.sandbox.network.web_fetch_mode = crate::agent::sandbox::NetworkMode::Allowlist;
        allow_pol.sandbox.network.allowed_loopback_ports.push(port);
        let fetched = fetch_to_temp_file_with_limit_and_root(
            &format!("http://127.0.0.1:{port}/redir"),
            &allow_pol,
            4096,
            root.path(),
        )
        .await
        .unwrap();
        let saved_path = fetched.path.clone();
        let saved_dir = saved_path.parent().unwrap().to_path_buf();
        assert!(saved_path.exists());
        assert_eq!(std::fs::read(&saved_path).unwrap(), png_bytes);
        assert_eq!(
            fetched.content_disposition.as_deref(),
            Some("attachment; filename=\"real.png\"")
        );
        assert!(fetched.final_url.ends_with("/asset"));
        let resolved = crate::artifact_mime::resolve_remote_artifact(
            &std::fs::read(&saved_path).unwrap(),
            fetched.content_type.as_deref(),
            fetched.content_disposition.as_deref(),
            &fetched.final_url,
            &format!("http://127.0.0.1:{port}/redir"),
        )
        .unwrap();
        assert_eq!(resolved.name, "real.png");
        assert_eq!(resolved.mime, "image/png");
        drop(fetched);
        assert!(!saved_path.exists());
        assert!(!saved_dir.exists());

        // 2. Size limits: Content-Length, streaming chunk, and gzip decompression leave zero temp dirs.
        for path in ["/big-cl", "/big-stream", "/gzip-bomb"] {
            let err = fetch_to_temp_file_with_limit_and_root(
                &format!("http://127.0.0.1:{port}{path}"),
                &allow_pol,
                64,
                root.path(),
            )
            .await
            .err()
            .unwrap();
            assert!(err.contains("exceeds"), "{path}: {err}");
            assert_eq!(
                std::fs::read_dir(root.path()).unwrap().count(),
                0,
                "leaked temp dir after {path}"
            );
        }

        // 3. Disguised 200 OK HTML on .png URL fails artifact resolution.
        let fake = fetch_to_temp_file_with_limit_and_root(
            &format!("http://127.0.0.1:{port}/fake.png"),
            &allow_pol,
            4096,
            root.path(),
        )
        .await
        .unwrap();
        let fake_bytes = std::fs::read(&fake.path).unwrap();
        let err = crate::artifact_mime::resolve_remote_artifact(
            &fake_bytes,
            fake.content_type.as_deref(),
            fake.content_disposition.as_deref(),
            &fake.final_url,
            &fake.final_url,
        )
        .unwrap_err();
        assert!(err.contains("text/html"), "{err}");
        drop(fake);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

        // 4. `web_fetch_mode == Off` blocks even allowed loopback with `/sandbox` hint.
        let mut off_pol = allow_pol.clone();
        off_pol.sandbox.network.web_fetch_mode = crate::agent::sandbox::NetworkMode::Off;
        let off_err = fetch_to_temp_file_with_limit_and_root(
            &format!("http://127.0.0.1:{port}/asset"),
            &off_pol,
            4096,
            root.path(),
        )
        .await
        .err()
        .unwrap();
        assert!(off_err.contains("/sandbox"), "{off_err}");

        // 5. `PrivateNetworkPolicy::Ask` on loopback yields escalation error with `/sandbox` hint.
        let mut ask_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        ask_pol.sandbox.network.private_network = crate::agent::sandbox::PrivateNetworkPolicy::Ask;
        let ask_err = fetch_to_temp_file_with_limit_and_root(
            &format!("http://127.0.0.1:{port}/asset"),
            &ask_pol,
            4096,
            root.path(),
        )
        .await
        .err()
        .unwrap();
        assert!(ask_err.contains("/sandbox"), "{ask_err}");

        // 6. `Allowlist` policy distinguishes `UserAttachment` (public allowed) vs `Tool` (blocked/ask),
        //    while still enforcing `deny_domains`, cloud metadata, and public-to-private redirects.
        use crate::agent::sandbox::{
            authorize_with_resolved_ips, NetworkChannel, NetworkMode, NetworkVerdict,
        };
        let pub_addr = [SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            443,
        )];
        let priv_addr = [SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 80)];
        let mut al_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        al_pol.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;
        al_pol
            .sandbox
            .network
            .deny_domains
            .push("evil.example".into());
        assert!(matches!(
            authorize_with_resolved_ips(
                &al_pol,
                "school.example.org",
                443,
                &pub_addr,
                NetworkChannel::UserAttachment,
                "GET",
                false
            ),
            NetworkVerdict::Allowed { .. }
        ));
        assert!(!matches!(
            authorize_with_resolved_ips(
                &al_pol,
                "school.example.org",
                443,
                &pub_addr,
                NetworkChannel::WebFetch,
                "GET",
                false
            ),
            NetworkVerdict::Allowed { .. }
        ));
        assert!(matches!(
            authorize_with_resolved_ips(
                &al_pol,
                "evil.example",
                443,
                &pub_addr,
                NetworkChannel::UserAttachment,
                "GET",
                false
            ),
            NetworkVerdict::DeniedHard { .. }
        ));
        assert!(matches!(
            authorize_with_resolved_ips(
                &al_pol,
                "internal.example",
                80,
                &priv_addr,
                NetworkChannel::UserAttachment,
                "GET",
                true
            ),
            NetworkVerdict::DeniedHard { .. }
        ));
        assert!(fetch_to_temp_file_with_limit_and_root(
            "http://169.254.169.254/latest/meta-data/",
            &al_pol,
            4096,
            root.path(),
        )
        .await
        .is_err());

        server.abort();
    }

    #[tokio::test]
    async fn aborted_mid_flight_download_cleans_up_temp_dir_and_blocks_https_downgrade() {
        let https_url = Url::parse("https://example.com/a.png").unwrap();
        let http_url = Url::parse("http://example.com/a.png").unwrap();
        let default_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        let yolo_pol = crate::agent::sandbox::ExecutionPolicy::yolo();
        assert!(is_blocked_https_downgrade(
            &default_pol,
            &https_url,
            &http_url
        ));
        assert!(!is_blocked_https_downgrade(
            &yolo_pol, &https_url, &http_url
        ));
        assert!(!is_blocked_https_downgrade(
            &default_pol,
            &https_url,
            &https_url
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npartial";
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.flush().await;
            let _ = hold_rx.await;
        });

        let root = tempfile::tempdir().unwrap();
        let mut pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        pol.sandbox.network.allowed_loopback_ports.push(port);
        let root_path = root.path().to_path_buf();
        let task = tokio::spawn(async move {
            fetch_to_temp_file_with_limit_and_root(
                &format!("http://127.0.0.1:{port}/slow"),
                &pol,
                4096,
                &root_path,
            )
            .await
        });

        // Wait until the streaming download creates its temp directory and writes the partial chunk.
        let mut created = false;
        for _ in 0..100 {
            if std::fs::read_dir(root.path()).unwrap().count() > 0 {
                created = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(created, "expected temp dir to be created before abort");

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "aborted download must clean up temp dir on Drop"
        );

        let _ = hold_tx.send(());
        server.abort();
    }
}
