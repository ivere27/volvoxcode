//! Unified domain + IP CIDR + DNS IP-pinning network policy evaluator shared by
//! both the host HTTP CONNECT/SOCKS5 proxy (`run_shell`) and `web_fetch`/`browser_fetch`.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::rpc::pb::EscalationKind;

use super::policy::{BuiltinWebAllowlistMode, ExecutionPolicy, NetworkMode, PrivateNetworkPolicy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkChannel {
    Shell,
    WebFetch,
    /// Explicit user-initiated `@http(s)://...` attachment download.
    /// In `Allowlist` mode, public destinations bypass domain allowlists while
    /// `Off`, cloud metadata, `deny_domains`/`deny_cidrs`, and private-network rules remain enforced.
    UserAttachment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkVerdict {
    Allowed {
        pinned_addrs: Vec<SocketAddr>,
    },
    NeedsEscalation {
        kind: EscalationKind,
        target_resource: String,
        risk_warning: Option<String>,
        pinned_addrs: Vec<SocketAddr>,
    },
    DeniedHard {
        reason: String,
    },
}

/// Built-in cloud metadata CIDRs ALWAYS denied unless `--yolo` is active.
const CLOUD_METADATA_CIDRS: &[&str] = &[
    "169.254.169.254/32",
    "169.254.170.2/32",
    "fd00:ec2::254/128",
    "100.100.100.200/32",
];

/// Built-in cloud metadata hostnames ALWAYS denied unless `--yolo` is active.
const CLOUD_METADATA_DOMAINS: &[&str] =
    &["metadata.google.internal", "metadata.goog", "instance-data"];

/// Built-in preapproved public search & official developer documentation domains
/// for read-only `GET`/`HEAD` requests from `web_fetch`/`browser_fetch` ONLY.
const BUILTIN_WEB_ALLOWLIST_DOMAINS: &[&str] = &[
    // Search engines (exact hosts only — excludes mail/drive/docs/console.cloud.google.com)
    "google.com",
    "www.google.com",
    "duckduckgo.com",
    "html.duckduckgo.com",
    "lite.duckduckgo.com",
    "search.brave.com",
    "www.bing.com",
    "bing.com",
    // Code hosts, raw content & public read-only APIs
    "github.com",
    "api.github.com",
    "raw.githubusercontent.com",
    "gist.github.com",
    "gist.githubusercontent.com",
    "docs.github.com",
    "gitlab.com",
    "docs.gitlab.com",
    "bitbucket.org",
    "codeberg.org",
    "sr.ht",
    // Rust
    "docs.rs",
    "crates.io",
    "doc.rust-lang.org",
    "rust-lang.org",
    "forge.rust-lang.org",
    "rust-lang.github.io",
    // JavaScript, TypeScript & Web
    "developer.mozilla.org",
    "nodejs.org",
    "www.npmjs.com",
    "npmjs.com",
    "registry.npmjs.org",
    "www.typescriptlang.org",
    "typescriptlang.org",
    "tc39.es",
    "web.dev",
    "caniuse.com",
    "react.dev",
    "vuejs.org",
    "svelte.dev",
    "nextjs.org",
    "vitejs.dev",
    "tailwindcss.com",
    "deno.land",
    "docs.deno.com",
    "bun.sh",
    // Python & Data/ML
    "docs.python.org",
    "www.python.org",
    "python.org",
    "peps.python.org",
    "pypi.org",
    "docs.astral.sh",
    "fastapi.tiangolo.com",
    "docs.djangoproject.com",
    "docs.pydantic.dev",
    "numpy.org",
    "pandas.pydata.org",
    "pytorch.org",
    "scikit-learn.org",
    "huggingface.co",
    // Go, JVM, C/C++, .NET, Apple, Zig, Ruby, PHP, Elixir, Dart/Flutter
    "pkg.go.dev",
    "go.dev",
    "docs.oracle.com",
    "kotlinlang.org",
    "docs.spring.io",
    "central.sonatype.com",
    "search.maven.org",
    "en.cppreference.com",
    "cppreference.com",
    "isocpp.org",
    "learn.microsoft.com",
    "www.nuget.org",
    "nuget.org",
    "swift.org",
    "developer.apple.com",
    "ziglang.org",
    "ruby-doc.org",
    "rubygems.org",
    "guides.rubyonrails.org",
    "www.php.net",
    "php.net",
    "packagist.org",
    "hexdocs.pm",
    "hex.pm",
    "elixir-lang.org",
    "dart.dev",
    "pub.dev",
    "docs.flutter.dev",
    // Databases, Systems, Containers & Cloud Docs (docs-only, never consoles)
    "www.postgresql.org",
    "postgresql.org",
    "dev.mysql.com",
    "www.sqlite.org",
    "sqlite.org",
    "redis.io",
    "www.mongodb.com",
    "clickhouse.com",
    "kubernetes.io",
    "docs.docker.com",
    "hub.docker.com",
    "registry.terraform.io",
    "developer.hashicorp.com",
    "docs.aws.amazon.com",
    "cloud.google.com",
    "developers.cloudflare.com",
    "nginx.org",
    "httpd.apache.org",
    "www.kernel.org",
    "kernel.org",
    "wiki.archlinux.org",
    "man7.org",
    "pubs.opengroup.org",
    "systemd.io",
    "llvm.org",
    "gcc.gnu.org",
    "www.gnu.org",
    "gnu.org",
    "cmake.org",
    "git-scm.com",
    // AI / Model API Docs (docs-only, never dashboard consoles)
    "docs.anthropic.com",
    "docs.claude.com",
    "ai.google.dev",
    "arxiv.org",
    // Q&A, Standards, Specs & Security Advisories
    "stackoverflow.com",
    "stackexchange.com",
    "serverfault.com",
    "superuser.com",
    "askubuntu.com",
    "*.wikipedia.org",
    "www.w3.org",
    "w3.org",
    "datatracker.ietf.org",
    "www.rfc-editor.org",
    "rfc-editor.org",
    "spec.openapis.org",
    "graphql.org",
    "protobuf.dev",
    "grpc.io",
    "semver.org",
    "spdx.org",
    "opensource.org",
    "owasp.org",
    "nvd.nist.gov",
    "cve.mitre.org",
    "osv.dev",
];

/// Lightweight IPv4/IPv6 CIDR representation using only `std::net`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr {
    network: IpAddr,
    prefix_len: u8,
}

impl IpCidr {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
            let ip: IpAddr = ip_part.trim().parse().ok()?;
            let prefix_len: u8 = prefix_part.trim().parse().ok()?;
            let max_bits = match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            if prefix_len > max_bits {
                return None;
            }
            Some(Self {
                network: ip,
                prefix_len,
            })
        } else {
            let ip: IpAddr = trimmed.parse().ok()?;
            let prefix_len = match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Some(Self {
                network: ip,
                prefix_len,
            })
        }
    }

    pub fn contains(&self, addr: IpAddr) -> bool {
        match (self.network, addr) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - u32::from(self.prefix_len));
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - u32::from(self.prefix_len));
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            (IpAddr::V4(net), IpAddr::V6(ip)) => {
                if let Some(mapped) = ip.to_ipv4_mapped() {
                    Self {
                        network: IpAddr::V4(net),
                        prefix_len: self.prefix_len,
                    }
                    .contains(IpAddr::V4(mapped))
                } else {
                    false
                }
            }
            (IpAddr::V6(_), IpAddr::V4(_)) => false,
        }
    }
}

/// Matches a domain against a pattern (`example.com` exact or `*.example.com` subdomain wildcard).
pub fn domain_matches(host: &str, pattern: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let p = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || p.is_empty() {
        return false;
    }
    if let Some(suffix) = p.strip_prefix("*.") {
        if suffix.is_empty() {
            return false;
        }
        // `*.example.com` matches `a.example.com` and `a.b.example.com`, NOT `evil-example.com`
        h.ends_with(&format!(".{suffix}"))
    } else {
        h == p
    }
}

pub fn is_cloud_metadata_host(host: &str) -> bool {
    CLOUD_METADATA_DOMAINS
        .iter()
        .any(|d| domain_matches(host, d))
}

pub fn is_cloud_metadata_ip(ip: IpAddr) -> bool {
    CLOUD_METADATA_CIDRS
        .iter()
        .filter_map(|c| IpCidr::parse(c))
        .any(|cidr| cidr.contains(ip))
}

pub fn is_private_or_local_ip(ip: IpAddr) -> bool {
    crate::web::is_disallowed_ip(ip)
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub fn is_private_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local")
}

pub fn is_builtin_web_allowed(host: &str) -> bool {
    BUILTIN_WEB_ALLOWLIST_DOMAINS
        .iter()
        .any(|pat| domain_matches(host, pat))
}

/// Resolves DNS once (with a 5s timeout) and authorizes the destination against `ExecutionPolicy`,
/// returning `NetworkVerdict::Allowed { pinned_addrs }` so callers connect strictly to the
/// validated IP addresses (preventing DNS rebinding).
pub async fn resolve_and_authorize(
    policy: &ExecutionPolicy,
    host: &str,
    port: u16,
    channel: NetworkChannel,
    method: &str,
    is_redirect_from_public: bool,
) -> NetworkVerdict {
    let clean_host = host.trim().trim_start_matches('[').trim_end_matches(']');

    let addrs = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        // Check hard-denied domains & channel OFF before even doing DNS lookup.
        if !policy.is_yolo() {
            if is_cloud_metadata_host(clean_host) {
                return NetworkVerdict::DeniedHard {
                    reason: format!("blocked cloud metadata host '{clean_host}'"),
                };
            }
            if policy
                .sandbox
                .network
                .deny_domains
                .iter()
                .any(|pat| domain_matches(clean_host, pat))
            {
                return NetworkVerdict::DeniedHard {
                    reason: format!("blocked by deny_domains rule: '{clean_host}'"),
                };
            }
            let mode = channel_mode(policy, channel);
            if mode == NetworkMode::Off {
                return NetworkVerdict::DeniedHard {
                    reason: format!("outbound network is OFF for {channel:?}"),
                };
            }
        }

        let resolved = match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((clean_host, port)),
        )
        .await
        {
            Ok(Ok(iter)) => iter.collect::<Vec<_>>(),
            Ok(Err(e)) => {
                return NetworkVerdict::DeniedHard {
                    reason: format!("cannot resolve host '{clean_host}': {e}"),
                };
            }
            Err(_) => {
                return NetworkVerdict::DeniedHard {
                    reason: format!("DNS lookup timed out for '{clean_host}'"),
                };
            }
        };
        if resolved.is_empty() {
            return NetworkVerdict::DeniedHard {
                reason: format!("no addresses resolved for '{clean_host}'"),
            };
        }
        resolved
    };

    authorize_with_resolved_ips(
        policy,
        clean_host,
        port,
        &addrs,
        channel,
        method,
        is_redirect_from_public,
    )
}

/// Pure authorization function over already-resolved `SocketAddr`s (enables deterministic unit
/// testing of DNS rebinding, CIDR precedence, private network policy, and built-in allowlists).
pub fn authorize_with_resolved_ips(
    policy: &ExecutionPolicy,
    host: &str,
    port: u16,
    resolved_addrs: &[SocketAddr],
    channel: NetworkChannel,
    method: &str,
    is_redirect_from_public: bool,
) -> NetworkVerdict {
    if policy.is_yolo() {
        return NetworkVerdict::Allowed {
            pinned_addrs: resolved_addrs.to_vec(),
        };
    }

    let net = &policy.sandbox.network;

    // 1. Cloud metadata hard-deny (always enforced unless --yolo).
    if is_cloud_metadata_host(host) {
        return NetworkVerdict::DeniedHard {
            reason: format!("blocked cloud metadata host '{host}'"),
        };
    }
    for addr in resolved_addrs {
        if is_cloud_metadata_ip(addr.ip()) {
            return NetworkVerdict::DeniedHard {
                reason: format!("blocked cloud metadata IP {} for '{host}'", addr.ip()),
            };
        }
    }

    // 2. Explicit deny_domains & deny_cidrs (highest user precedence).
    if net.deny_domains.iter().any(|pat| domain_matches(host, pat)) {
        return NetworkVerdict::DeniedHard {
            reason: format!("blocked by deny_domains rule: '{host}'"),
        };
    }
    let deny_cidrs: Vec<IpCidr> = net
        .deny_cidrs
        .iter()
        .filter_map(|c| IpCidr::parse(c))
        .collect();
    for addr in resolved_addrs {
        if deny_cidrs.iter().any(|c| c.contains(addr.ip())) {
            return NetworkVerdict::DeniedHard {
                reason: format!("blocked by deny_cidrs rule: {} ('{host}')", addr.ip()),
            };
        }
    }

    let allow_cidrs: Vec<IpCidr> = net
        .allow_cidrs
        .iter()
        .filter_map(|c| IpCidr::parse(c))
        .collect();

    // 3. Private / loopback / link-local IP policy (checked on ALL resolved IPs).
    let private_ip = resolved_addrs
        .iter()
        .find(|a| is_private_or_local_ip(a.ip()));
    if let Some(priv_addr) = private_ip {
        if is_redirect_from_public && net.private_network != PrivateNetworkPolicy::Allow {
            return NetworkVerdict::DeniedHard {
                reason: format!(
                    "blocked public-to-private redirect to '{host}' ({}:{})",
                    priv_addr.ip(),
                    priv_addr.port()
                ),
            };
        }

        let explicitly_allowed_cidr = !resolved_addrs.is_empty()
            && resolved_addrs
                .iter()
                .all(|a| allow_cidrs.iter().any(|c| c.contains(a.ip())));
        let explicitly_allowed_loopback = !resolved_addrs.is_empty()
            && resolved_addrs.iter().all(|a| is_loopback_ip(a.ip()))
            && net.allowed_loopback_ports.contains(&port);

        if explicitly_allowed_cidr || explicitly_allowed_loopback {
            if channel_mode(policy, channel) == NetworkMode::Off {
                return NetworkVerdict::DeniedHard {
                    reason: format!("outbound network is OFF for {channel:?}"),
                };
            }
            return NetworkVerdict::Allowed {
                pinned_addrs: resolved_addrs.to_vec(),
            };
        }

        match net.private_network {
            PrivateNetworkPolicy::Allow => {
                // Still respect channel_mode == Off
                if channel_mode(policy, channel) == NetworkMode::Off {
                    return NetworkVerdict::DeniedHard {
                        reason: format!("outbound network is OFF for {channel:?}"),
                    };
                }
                return NetworkVerdict::Allowed {
                    pinned_addrs: resolved_addrs.to_vec(),
                };
            }
            PrivateNetworkPolicy::Ask => {
                if channel_mode(policy, channel) == NetworkMode::Off {
                    return NetworkVerdict::DeniedHard {
                        reason: format!("outbound network is OFF for {channel:?}"),
                    };
                }
                if policy.sandbox.allow_escalation {
                    return NetworkVerdict::NeedsEscalation {
                        kind: EscalationKind::PrivateNetwork,
                        target_resource: format!("{host} ({}:{})", priv_addr.ip(), port),
                        risk_warning: Some(format!(
                            "Private/local network access to {host} resolved to {}:{}",
                            priv_addr.ip(),
                            port
                        )),
                        pinned_addrs: resolved_addrs.to_vec(),
                    };
                }
                return NetworkVerdict::DeniedHard {
                    reason: format!(
                        "blocked private/local address {} for '{host}' (escalation disabled)",
                        priv_addr.ip()
                    ),
                };
            }
            PrivateNetworkPolicy::Deny => {
                return NetworkVerdict::DeniedHard {
                    reason: format!(
                        "blocked private/local address {} for '{host}'",
                        priv_addr.ip()
                    ),
                };
            }
        }
    }

    // 4. Channel mode evaluation for public destinations.
    let mode = channel_mode(policy, channel);
    match mode {
        NetworkMode::Off => NetworkVerdict::DeniedHard {
            reason: format!("outbound network is OFF for {channel:?}"),
        },
        NetworkMode::Unrestricted | NetworkMode::AllowPublic => NetworkVerdict::Allowed {
            pinned_addrs: resolved_addrs.to_vec(),
        },
        NetworkMode::Allowlist => {
            let domain_allowed = net
                .allow_domains
                .iter()
                .any(|pat| domain_matches(host, pat));
            let cidr_allowed = !resolved_addrs.is_empty()
                && resolved_addrs
                    .iter()
                    .all(|a| allow_cidrs.iter().any(|c| c.contains(a.ip())));
            let is_readonly_method =
                matches!(method.trim().to_ascii_uppercase().as_str(), "GET" | "HEAD");
            let builtin_allowed = channel == NetworkChannel::WebFetch
                && is_readonly_method
                && net.builtin_web_allowlist == BuiltinWebAllowlistMode::SearchAndDevDocs
                && is_builtin_web_allowed(host);
            let explicit_user_attachment = channel == NetworkChannel::UserAttachment
                && is_readonly_method
                && !resolved_addrs.is_empty();

            if domain_allowed || cidr_allowed || builtin_allowed || explicit_user_attachment {
                NetworkVerdict::Allowed {
                    pinned_addrs: resolved_addrs.to_vec(),
                }
            } else if policy.sandbox.allow_escalation {
                NetworkVerdict::NeedsEscalation {
                    kind: EscalationKind::NetworkDomain,
                    target_resource: host.to_string(),
                    risk_warning: None,
                    pinned_addrs: resolved_addrs.to_vec(),
                }
            } else {
                NetworkVerdict::DeniedHard {
                    reason: format!(
                        "host '{host}' is not in network allowlist (escalation disabled)"
                    ),
                }
            }
        }
    }
}

fn channel_mode(policy: &ExecutionPolicy, channel: NetworkChannel) -> NetworkMode {
    match channel {
        NetworkChannel::Shell => policy.sandbox.network.shell_mode,
        NetworkChannel::WebFetch | NetworkChannel::UserAttachment => {
            policy.sandbox.network.web_fetch_mode
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn pub_addr(port: u16) -> Vec<SocketAddr> {
        vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            port,
        )]
    }

    #[test]
    fn cidr_and_domain_matching_work() {
        let v4 = IpCidr::parse("10.0.0.0/8").unwrap();
        assert!(v4.contains(IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))));
        assert!(!v4.contains(IpAddr::V4(Ipv4Addr::new(11, 0, 0, 1))));
        // IPv4-mapped IPv6
        assert!(v4.contains(IpAddr::V6("::ffff:10.2.3.4".parse::<Ipv6Addr>().unwrap())));

        let v6 = IpCidr::parse("fd00:ec2::254/128").unwrap();
        assert!(v6.contains(IpAddr::V6("fd00:ec2::254".parse::<Ipv6Addr>().unwrap())));
        assert!(!v6.contains(IpAddr::V6("fd00:ec2::255".parse::<Ipv6Addr>().unwrap())));

        assert!(domain_matches("en.wikipedia.org", "*.wikipedia.org"));
        assert!(!domain_matches("evil-wikipedia.org", "*.wikipedia.org"));
        assert!(!domain_matches("wikipedia.org", "*.wikipedia.org"));
        assert!(domain_matches("DOCS.RS.", "docs.rs"));
    }

    #[test]
    fn builtin_web_allowlist_applies_only_to_web_fetch_get_and_never_shell() {
        let mut policy = ExecutionPolicy::default_coding();
        policy.sandbox.network.shell_mode = NetworkMode::Allowlist;
        policy.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;

        // web_fetch GET docs.rs -> Allowed
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "docs.rs",
                443,
                &pub_addr(443),
                NetworkChannel::WebFetch,
                "GET",
                false
            ),
            NetworkVerdict::Allowed { .. }
        ));

        // web_fetch POST docs.rs -> NOT auto-allowed by builtin list!
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "docs.rs",
                443,
                &pub_addr(443),
                NetworkChannel::WebFetch,
                "POST",
                false
            ),
            NetworkVerdict::NeedsEscalation {
                kind: EscalationKind::NetworkDomain,
                ..
            }
        ));

        // run_shell CONNECT docs.rs -> NOT inherited from builtin web allowlist!
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "docs.rs",
                443,
                &pub_addr(443),
                NetworkChannel::Shell,
                "CONNECT",
                false
            ),
            NetworkVerdict::NeedsEscalation {
                kind: EscalationKind::NetworkDomain,
                ..
            }
        ));

        // deny_domains always overrides builtin web allowlist
        policy.sandbox.network.deny_domains.push("docs.rs".into());
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "docs.rs",
                443,
                &pub_addr(443),
                NetworkChannel::WebFetch,
                "GET",
                false
            ),
            NetworkVerdict::DeniedHard { .. }
        ));
    }

    #[test]
    fn builtin_web_allowlist_includes_api_github_and_broad_dev_domains() {
        let mut policy = ExecutionPolicy::default_coding();
        policy.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;
        for host in [
            "api.github.com",
            "gitlab.com",
            "registry.npmjs.org",
            "docs.aws.amazon.com",
            "docs.anthropic.com",
            "docs.claude.com",
            "protobuf.dev",
            "osv.dev",
        ] {
            assert!(
                matches!(
                    authorize_with_resolved_ips(
                        &policy,
                        host,
                        443,
                        &pub_addr(443),
                        NetworkChannel::WebFetch,
                        "GET",
                        false
                    ),
                    NetworkVerdict::Allowed { .. }
                ),
                "expected builtin web allowlist to allow GET {host}"
            );
        }
        // Mail/console/arbitrary domains remain blocked by default allowlist
        for host in [
            "mail.google.com",
            "console.cloud.google.com",
            "platform.openai.com",
            "evil.example",
        ] {
            assert!(
                matches!(
                    authorize_with_resolved_ips(
                        &policy,
                        host,
                        443,
                        &pub_addr(443),
                        NetworkChannel::WebFetch,
                        "GET",
                        false
                    ),
                    NetworkVerdict::NeedsEscalation {
                        kind: EscalationKind::NetworkDomain,
                        ..
                    }
                ),
                "expected builtin web allowlist to block GET {host}"
            );
        }
    }

    #[test]
    fn cloud_metadata_and_public_to_private_redirects_are_hard_denied() {
        let mut policy = ExecutionPolicy::default_coding();
        policy.sandbox.network.private_network = PrivateNetworkPolicy::Allow;

        // Cloud metadata is ALWAYS denied even under PrivateNetworkPolicy::Allow
        let meta_ip = vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            80,
        )];
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "169.254.169.254",
                80,
                &meta_ip,
                NetworkChannel::WebFetch,
                "GET",
                false
            ),
            NetworkVerdict::DeniedHard { .. }
        ));

        // Public -> private redirect is denied when private_network == Ask
        policy.sandbox.network.private_network = PrivateNetworkPolicy::Ask;
        let priv_ip = vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            80,
        )];
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "internal.corp",
                80,
                &priv_ip,
                NetworkChannel::WebFetch,
                "GET",
                true
            ),
            NetworkVerdict::DeniedHard { .. }
        ));

        // Direct private access under Ask -> NeedsEscalation(PrivateNetwork)
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "internal.corp",
                80,
                &priv_ip,
                NetworkChannel::WebFetch,
                "GET",
                false
            ),
            NetworkVerdict::NeedsEscalation {
                kind: EscalationKind::PrivateNetwork,
                ..
            }
        ));

        // Explicit loopback port allowlist works without prompt
        policy.sandbox.network.allowed_loopback_ports.push(3000);
        let lo = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3000)];
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "localhost",
                3000,
                &lo,
                NetworkChannel::WebFetch,
                "GET",
                false
            ),
            NetworkVerdict::Allowed { .. }
        ));
    }

    #[test]
    fn yolo_bypasses_all_network_rules() {
        let policy = ExecutionPolicy::yolo();
        let meta_ip = vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            80,
        )];
        assert!(matches!(
            authorize_with_resolved_ips(
                &policy,
                "169.254.169.254",
                80,
                &meta_ip,
                NetworkChannel::Shell,
                "CONNECT",
                true
            ),
            NetworkVerdict::Allowed { .. }
        ));
    }
}
