//! Lightweight host HTTP CONNECT + plain HTTP + SOCKS5 network proxy enforcing
//! `NetworkRuleEvaluator` (`SharedExecutionPolicy`) with strict IP-pinned upstream connects.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::net_policy::{resolve_and_authorize, NetworkChannel, NetworkVerdict};
use super::policy::SharedExecutionPolicy;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADER_BYTES: usize = 32 * 1024;

/// Running host network proxy bound to either a Unix Domain Socket (Linux bwrap)
/// or loopback TCP port (macOS Seatbelt / Windows / tests).
pub struct SandboxNetworkProxy {
    pub tcp_addr: Option<SocketAddr>,
    pub uds_path: Option<PathBuf>,
    task: JoinHandle<()>,
}

impl SandboxNetworkProxy {
    /// Starts the proxy on a loopback TCP port `127.0.0.1:0`.
    pub async fn start_tcp(policy: SharedExecutionPolicy) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let pol = policy.clone();
                tokio::spawn(async move {
                    let _ = handle_client(stream, pol).await;
                });
            }
        });
        Ok(Self {
            tcp_addr: Some(addr),
            uds_path: None,
            task,
        })
    }

    /// Starts the proxy on a Unix Domain Socket (Linux `bwrap` + `vxc __sandbox-exec` relay).
    #[cfg(unix)]
    pub async fn start_uds(path: &Path, policy: SharedExecutionPolicy) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path)?;
        let uds_owned = path.to_path_buf();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let pol = policy.clone();
                tokio::spawn(async move {
                    let _ = handle_client(stream, pol).await;
                });
            }
        });
        Ok(Self {
            tcp_addr: None,
            uds_path: Some(uds_owned),
            task,
        })
    }

    pub fn tcp_url(&self) -> Option<String> {
        self.tcp_addr.map(|a| format!("http://{a}"))
    }
}

/// Lazy-startable, cloneable handle to a session's [`SandboxNetworkProxy`].
/// Allows a run that started with `shell_mode = Off` or `--yolo` to start the
/// host network proxy on demand when a live policy update switches `shell_mode`
/// to `Allowlist` or `AllowPublic` mid-turn.
#[derive(Clone)]
pub struct LiveNetworkProxy {
    inner: std::sync::Arc<std::sync::Mutex<Option<SandboxNetworkProxy>>>,
    runtime: tokio::runtime::Handle,
    policy: SharedExecutionPolicy,
    #[cfg(target_os = "linux")]
    uds_path: Option<PathBuf>,
}

impl std::fmt::Debug for LiveNetworkProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let started = self.inner.lock().map(|g| g.is_some()).unwrap_or(false);
        f.debug_struct("LiveNetworkProxy")
            .field("started", &started)
            .finish()
    }
}

impl LiveNetworkProxy {
    pub fn new(
        runtime: tokio::runtime::Handle,
        policy: SharedExecutionPolicy,
        #[cfg(target_os = "linux")] uds_path: Option<PathBuf>,
    ) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(None)),
            runtime,
            policy,
            #[cfg(target_os = "linux")]
            uds_path,
        }
    }

    pub fn ensure_started(&self) -> (Option<PathBuf>, Option<u16>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(proxy) = guard.as_ref() {
            return (proxy.uds_path.clone(), proxy.tcp_addr.map(|a| a.port()));
        }
        let started = {
            let pol = self.policy.clone();
            #[cfg(target_os = "linux")]
            {
                if let Some(uds) = &self.uds_path {
                    self.runtime
                        .block_on(SandboxNetworkProxy::start_uds(uds, pol))
                        .ok()
                } else {
                    self.runtime
                        .block_on(SandboxNetworkProxy::start_tcp(pol))
                        .ok()
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                self.runtime
                    .block_on(SandboxNetworkProxy::start_tcp(pol))
                    .ok()
            }
        };
        if let Some(proxy) = started {
            let res = (proxy.uds_path.clone(), proxy.tcp_addr.map(|a| a.port()));
            *guard = Some(proxy);
            res
        } else {
            (None, None)
        }
    }
}

impl Drop for SandboxNetworkProxy {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(p) = &self.uds_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn handle_client<S>(mut client: S, policy: SharedExecutionPolicy) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut first = [0u8; 1];
    if client.read_exact(&mut first).await.is_err() {
        return Ok(());
    }
    if first[0] == 0x05 {
        handle_socks5(client, policy).await
    } else {
        handle_http(client, first[0], policy).await
    }
}

async fn connect_pinned(addrs: &[SocketAddr]) -> Result<TcpStream, String> {
    let mut last_err = None;
    for &addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(e.to_string()),
            Err(_) => last_err = Some("connection timed out".into()),
        }
    }
    Err(last_err.unwrap_or_else(|| "no upstream addresses available".into()))
}

async fn handle_http<S>(
    mut client: S,
    first_byte: u8,
    policy: SharedExecutionPolicy,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(1024);
    buf.push(first_byte);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            let _ = client
                .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\n\r\n")
                .await;
            return Ok(());
        }
        let n = client.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_str.lines();
    let Some(request_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        return Ok(());
    };

    let pol = policy.snapshot();
    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = parse_host_port(target, 443) else {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\ninvalid CONNECT target")
                .await;
            return Ok(());
        };
        let pinned = match resolve_and_authorize(
            &pol,
            &host,
            port,
            NetworkChannel::Shell,
            "CONNECT",
            false,
        )
        .await
        {
            NetworkVerdict::Allowed { pinned_addrs } => pinned_addrs,
            NetworkVerdict::NeedsEscalation {
                target_resource, ..
            } => {
                let msg = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nBlocked by volvoxcode network policy: escalation required for '{target_resource}'\n"
                );
                let _ = client.write_all(msg.as_bytes()).await;
                return Ok(());
            }
            NetworkVerdict::DeniedHard { reason } => {
                let msg = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nBlocked by volvoxcode network policy: {reason}\n"
                );
                let _ = client.write_all(msg.as_bytes()).await;
                return Ok(());
            }
        };

        let mut upstream = match connect_pinned(&pinned).await {
            Ok(s) => s,
            Err(e) => {
                let msg = format!(
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{e}\n"
                );
                let _ = client.write_all(msg.as_bytes()).await;
                return Ok(());
            }
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let leftover = &buf[header_end + 4..];
        if !leftover.is_empty() {
            upstream.write_all(leftover).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        Ok(())
    } else {
        // Plain HTTP proxy request (e.g. `GET http://example.com/path HTTP/1.1`)
        let parsed = match crate::url_lite::Url::parse(target) {
            Ok(u) => u,
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\nexpected absolute HTTP URL")
                    .await;
                return Ok(());
            }
        };
        let Some(host) = parsed.host_str().map(str::to_owned) else {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\nmissing host")
                .await;
            return Ok(());
        };
        let port = parsed.port_or_known_default().unwrap_or(80);
        let pinned = match resolve_and_authorize(
            &pol,
            &host,
            port,
            NetworkChannel::Shell,
            method,
            false,
        )
        .await
        {
            NetworkVerdict::Allowed { pinned_addrs } => pinned_addrs,
            NetworkVerdict::NeedsEscalation {
                target_resource, ..
            } => {
                let msg = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nBlocked by volvoxcode network policy: escalation required for '{target_resource}'\n"
                );
                let _ = client.write_all(msg.as_bytes()).await;
                return Ok(());
            }
            NetworkVerdict::DeniedHard { reason } => {
                let msg = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nBlocked by volvoxcode network policy: {reason}\n"
                );
                let _ = client.write_all(msg.as_bytes()).await;
                return Ok(());
            }
        };

        let mut upstream = match connect_pinned(&pinned).await {
            Ok(s) => s,
            Err(e) => {
                let msg = format!(
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{e}\n"
                );
                let _ = client.write_all(msg.as_bytes()).await;
                return Ok(());
            }
        };

        // Rewrite request-line to origin-form and strip Proxy-Connection header
        let path_and_query = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };
        let mut rebuilt = format!("{method} {path_and_query} {version}\r\n");
        for line in lines {
            if line.to_ascii_lowercase().starts_with("proxy-connection:") {
                continue;
            }
            rebuilt.push_str(line);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("\r\n");
        upstream.write_all(rebuilt.as_bytes()).await?;
        let leftover = &buf[header_end + 4..];
        if !leftover.is_empty() {
            upstream.write_all(leftover).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        Ok(())
    }
}

async fn handle_socks5<S>(mut client: S, policy: SharedExecutionPolicy) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut nmethods = [0u8; 1];
    client.read_exact(&mut nmethods).await?;
    let mut methods = vec![0u8; nmethods[0] as usize];
    client.read_exact(&mut methods).await?;
    // Respond with No Authentication Required (0x00)
    client.write_all(&[0x05, 0x00]).await?;

    let mut hdr = [0u8; 4];
    client.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 || hdr[1] != 0x01 {
        // Only CONNECT (0x01) is supported
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Ok(());
    }

    let host = match hdr[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            IpAddr::V4(Ipv4Addr::from(ip)).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            client.read_exact(&mut domain).await?;
            String::from_utf8_lossy(&domain).into_owned()
        }
        0x04 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip).await?;
            IpAddr::V6(Ipv6Addr::from(ip)).to_string()
        }
        _ => {
            let _ = client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Ok(());
        }
    };
    let mut port_bytes = [0u8; 2];
    client.read_exact(&mut port_bytes).await?;
    let port = u16::from_be_bytes(port_bytes);

    let pol = policy.snapshot();
    let pinned =
        match resolve_and_authorize(&pol, &host, port, NetworkChannel::Shell, "CONNECT", false)
            .await
        {
            NetworkVerdict::Allowed { pinned_addrs } => pinned_addrs,
            NetworkVerdict::NeedsEscalation { .. } | NetworkVerdict::DeniedHard { .. } => {
                // 0x02 = Connection not allowed by ruleset
                let _ = client
                    .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Ok(());
            }
        };

    let mut upstream = match connect_pinned(&pinned).await {
        Ok(s) => s,
        Err(_) => {
            let _ = client
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Ok(());
        }
    };

    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_host_port(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse().ok()?
        } else {
            default_port
        };
        return Some((ip.to_string(), port));
    }
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        let port = p.parse().ok()?;
        Some((h.to_string(), port))
    } else {
        Some((trimmed.to_string(), default_port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::sandbox::policy::{ExecutionPolicy, NetworkMode};

    #[tokio::test]
    async fn proxy_blocks_disallowed_and_allows_explicit_loopback_port() {
        // Start a local echo HTTP server
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let mut pol = ExecutionPolicy::default_coding();
        pol.sandbox.network.shell_mode = NetworkMode::Allowlist;
        pol.sandbox.network.allowed_loopback_ports = vec![backend_port];
        let shared = SharedExecutionPolicy::new(pol);
        let proxy = SandboxNetworkProxy::start_tcp(shared).await.unwrap();
        let proxy_addr = proxy.tcp_addr.unwrap();

        // 1. Allowed loopback port succeeds via plain HTTP proxy
        let mut c1 = TcpStream::connect(proxy_addr).await.unwrap();
        c1.write_all(
            format!("GET http://127.0.0.1:{backend_port}/test HTTP/1.1\r\nHost: 127.0.0.1:{backend_port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut resp1 = String::new();
        c1.read_to_string(&mut resp1).await.unwrap();
        assert!(resp1.contains("200 OK"), "expected 200 OK, got: {resp1}");

        // 2. Cloud metadata 169.254.169.254:80 is blocked with 403 Forbidden
        let mut c2 = TcpStream::connect(proxy_addr).await.unwrap();
        c2.write_all(b"CONNECT 169.254.169.254:80 HTTP/1.1\r\nHost: 169.254.169.254:80\r\n\r\n")
            .await
            .unwrap();
        let mut resp2 = String::new();
        c2.read_to_string(&mut resp2).await.unwrap();
        assert!(
            resp2.contains("403 Forbidden"),
            "expected 403, got: {resp2}"
        );
    }
}
