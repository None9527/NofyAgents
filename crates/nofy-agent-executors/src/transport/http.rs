use nofy_agent_runtime::Error;
use nofy_tool::runtime::ToolError;
use reqwest::Url;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs},
    sync::Arc,
    time::Duration,
};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PolicyError {
    InsecureTransport,
    BlockedIp,
}

impl PolicyError {
    pub(crate) fn into_composition(self) -> Error {
        match self {
            Self::InsecureTransport => crate::composition(
                "sending credentials over plain HTTP to non-loopback hosts requires explicit allow_insecure_http",
            ),
            Self::BlockedIp => {
                crate::composition("HTTP target IP is blocked by private/link-local network policy")
            }
        }
    }

    pub(crate) fn into_tool_error(self) -> ToolError {
        match self {
            Self::InsecureTransport => crate::tool_error(
                "insecure_transport",
                "sending credentials over plain HTTP to non-loopback hosts requires explicit allow_insecure_http",
            ),
            Self::BlockedIp => crate::tool_error(
                "ssrf_blocked",
                "HTTP target IP is blocked by private/link-local network policy",
            ),
        }
    }
}

#[derive(Debug)]
pub(crate) enum ClientBuildError {
    Proxy,
    RootCertificate,
    ClientIdentity,
    Client,
}

pub(crate) fn parse_directory_base(value: &str) -> Result<Url, Error> {
    let base = Url::parse(value).map_err(|_| crate::composition("invalid HTTP connection base"))?;
    if !matches!(base.scheme(), "http" | "https")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
        || !base.path().ends_with('/')
    {
        return Err(crate::composition(
            "HTTP base requires an http(s) directory URL without credentials, query or fragment",
        ));
    }
    Ok(base)
}

pub(crate) fn parse_endpoint(value: &str, message: &str) -> Result<Url, Error> {
    let endpoint = Url::parse(value).map_err(|_| crate::composition(message))?;
    if !matches!(endpoint.scheme(), "http" | "https")
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(crate::composition(message));
    }
    Ok(endpoint)
}

pub(crate) fn join_endpoint(base: &Url, path: &str) -> Result<Url, Error> {
    if path.starts_with('/') || path.contains(['?', '#', '\\', '%']) {
        return Err(crate::composition(
            "HTTP path must be relative without query or fragment",
        ));
    }
    let url = base
        .join(path)
        .map_err(|_| crate::composition("invalid HTTP tool path"))?;
    if url.origin() != base.origin()
        || !url.path().starts_with(base.path())
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(crate::composition(
            "HTTP tool path escapes admitted connection",
        ));
    }
    Ok(url)
}

pub(crate) fn parse_host_ip(host: &str) -> Option<IpAddr> {
    let stripped = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    stripped.parse::<IpAddr>().ok()
}

pub(crate) fn is_loopback_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match parse_host_ip(host) {
        Some(IpAddr::V4(v4)) => v4.is_loopback(),
        Some(IpAddr::V6(v6)) => v6.is_loopback(),
        None => false,
    }
}

fn is_blocked_non_loopback_v4(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || a >= 240
}

fn is_blocked_non_loopback_v6(v6: Ipv6Addr) -> bool {
    let segments = v6.segments();
    let seg0 = segments[0];
    v6.is_unspecified()
        || v6.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
        || (seg0 & 0xffc0) == 0xfec0
        || (seg0 == 0x2001 && segments[1] == 0x0db8)
}

pub(crate) fn ip_allowed(ip: IpAddr, allow_loopback: bool, allow_private_networks: bool) -> bool {
    if allow_private_networks {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                allow_loopback
            } else {
                !is_blocked_non_loopback_v4(v4)
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                if v4.is_loopback() {
                    allow_loopback
                } else {
                    !is_blocked_non_loopback_v4(v4)
                }
            } else if v6.is_loopback() {
                allow_loopback
            } else {
                !is_blocked_non_loopback_v6(v6)
            }
        }
    }
}

pub(crate) fn validate_target_ip(
    url: &Url,
    allow_private_networks: bool,
) -> Result<(), PolicyError> {
    if let Some(host) = url.host_str()
        && let Some(ip) = parse_host_ip(host)
        && !ip_allowed(ip, is_loopback_url(url), allow_private_networks)
    {
        return Err(PolicyError::BlockedIp);
    }
    Ok(())
}

pub(crate) fn validate_network_policy(
    url: &Url,
    has_credentials: bool,
    allow_insecure_http: bool,
    allow_private_networks: bool,
) -> Result<(), PolicyError> {
    if has_credentials && url.scheme() == "http" && !is_loopback_url(url) && !allow_insecure_http {
        return Err(PolicyError::InsecureTransport);
    }
    validate_target_ip(url, allow_private_networks)
}

/// DNS resolver that enforces the SSRF/private-network policy on every resolved
/// address, closing DNS-rebinding gaps across HTTP tools, MCP HTTP, and model
/// connections.
pub(crate) struct GuardedResolver {
    allow_loopback: bool,
    allow_proxy_loopback_host: Option<String>,
    allow_private_networks: bool,
}

impl GuardedResolver {
    pub(crate) fn new(base: &Url, proxy: Option<&Url>, allow_private_networks: bool) -> Self {
        let allow_proxy_loopback_host = proxy.and_then(|proxy_url| {
            if is_loopback_url(proxy_url) {
                proxy_url.host_str().map(str::to_owned)
            } else {
                None
            }
        });
        Self {
            allow_loopback: is_loopback_url(base),
            allow_proxy_loopback_host,
            allow_private_networks,
        }
    }

    fn allows_loopback_for_host(&self, host: &str) -> bool {
        self.allow_loopback
            || self
                .allow_proxy_loopback_host
                .as_deref()
                .is_some_and(|allowed| host.eq_ignore_ascii_case(allowed))
    }

    #[cfg(test)]
    fn check_resolved(
        &self,
        host: &str,
        resolved: &[std::net::SocketAddr],
    ) -> Result<(), std::io::Error> {
        check_resolved_addrs(
            resolved,
            self.allows_loopback_for_host(host),
            self.allow_private_networks,
        )
    }
}

fn check_resolved_addrs(
    resolved: &[std::net::SocketAddr],
    allow_loopback: bool,
    allow_private_networks: bool,
) -> Result<(), std::io::Error> {
    if resolved.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "DNS resolution returned no addresses",
        ));
    }
    if resolved
        .iter()
        .any(|addr| !ip_allowed(addr.ip(), allow_loopback, allow_private_networks))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "resolved IP address is blocked by network policy",
        ));
    }
    Ok(())
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let allow_loopback = self.allows_loopback_for_host(&host);
        let allow_private_networks = self.allow_private_networks;
        Box::pin(async move {
            let resolved = tokio::task::spawn_blocking(move || {
                (host.as_str(), 0u16)
                    .to_socket_addrs()
                    .map(|addrs| addrs.collect::<Vec<_>>())
            })
            .await
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            check_resolved_addrs(&resolved, allow_loopback, allow_private_networks)
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let addrs: reqwest::dns::Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

pub(crate) struct ClientOptions<'a> {
    pub base: &'a Url,
    pub allow_private_networks: bool,
    pub timeout: Option<Duration>,
    pub connect_timeout: Duration,
    pub pool_idle_timeout: Duration,
    pub pool_max_idle_per_host: Option<usize>,
    pub no_retry: bool,
    pub tls_built_in_root_certs: Option<bool>,
    pub proxy_url: Option<&'a Url>,
    pub roots_pem: &'a [String],
    pub identity_pem: Option<&'a str>,
}

impl<'a> ClientOptions<'a> {
    pub(crate) fn standard(base: &'a Url, allow_private_networks: bool, no_retry: bool) -> Self {
        Self {
            base,
            allow_private_networks,
            timeout: None,
            connect_timeout: CONNECT_TIMEOUT,
            pool_idle_timeout: POOL_IDLE_TIMEOUT,
            pool_max_idle_per_host: None,
            no_retry,
            tls_built_in_root_certs: None,
            proxy_url: None,
            roots_pem: &[],
            identity_pem: None,
        }
    }
}

pub(crate) fn build_client(
    options: &ClientOptions<'_>,
) -> Result<reqwest::Client, ClientBuildError> {
    let resolver = Arc::new(GuardedResolver::new(
        options.base,
        options.proxy_url,
        options.allow_private_networks,
    ));
    let mut builder = reqwest::Client::builder()
        .connector_layer(tower::util::MapFutureLayer::new(|future| {
            let connecting = super::timing::Connecting::start();
            async move {
                let _connecting = connecting;
                future.await
            }
        }))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(options.connect_timeout)
        .pool_idle_timeout(options.pool_idle_timeout)
        .dns_resolver(resolver);
    if let Some(timeout) = options.timeout {
        builder = builder.timeout(timeout);
    }
    if let Some(max_idle) = options.pool_max_idle_per_host {
        builder = builder.pool_max_idle_per_host(max_idle);
    }
    if options.no_retry {
        builder = builder.retry(reqwest::retry::never());
    }
    if let Some(system_roots) = options.tls_built_in_root_certs {
        builder = builder.tls_built_in_root_certs(system_roots);
    }
    if let Some(proxy) = options.proxy_url {
        builder = builder
            .proxy(reqwest::Proxy::all(proxy.as_str()).map_err(|_| ClientBuildError::Proxy)?);
    }
    for pem in options.roots_pem {
        builder = builder.add_root_certificate(
            reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|_| ClientBuildError::RootCertificate)?,
        );
    }
    if let Some(identity) = options.identity_pem {
        builder = builder.identity(
            reqwest::Identity::from_pem(identity.as_bytes())
                .map_err(|_| ClientBuildError::ClientIdentity)?,
        );
    }
    builder.build().map_err(|_| ClientBuildError::Client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn ip_policy_blocks_metadata_private_unspecified_and_mapped_addresses() {
        for blocked in [
            "169.254.169.254",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.10",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!ip_allowed(ip, false, false), "{blocked}");
            assert!(!ip_allowed(ip, true, false), "{blocked} with loopback");
            assert!(ip_allowed(ip, false, true), "{blocked} with opt-in");
        }
        for loopback in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let ip: IpAddr = loopback.parse().unwrap();
            assert!(
                !ip_allowed(ip, false, false),
                "{loopback} non-loopback host"
            );
            assert!(ip_allowed(ip, true, false), "{loopback} loopback host");
        }
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        assert!(ip_allowed(public, false, false));
    }

    #[test]
    fn credential_transport_rejects_non_loopback_plaintext_http_by_default() {
        let remote_http = Url::parse("http://example.invalid/api/").unwrap();
        assert_eq!(
            validate_network_policy(&remote_http, true, false, false),
            Err(PolicyError::InsecureTransport)
        );
        assert!(validate_network_policy(&remote_http, false, false, false).is_ok());
        assert!(validate_network_policy(&remote_http, true, true, false).is_ok());

        let local_http = Url::parse("http://127.0.0.1:8080/api/").unwrap();
        assert!(validate_network_policy(&local_http, true, false, false).is_ok());

        let remote_https = Url::parse("https://example.invalid/api/").unwrap();
        assert!(validate_network_policy(&remote_https, true, false, false).is_ok());

        let metadata = Url::parse("http://169.254.169.254/latest/").unwrap();
        assert_eq!(
            validate_network_policy(&metadata, false, false, false),
            Err(PolicyError::BlockedIp)
        );
        assert!(validate_network_policy(&metadata, false, false, true).is_ok());
    }

    #[test]
    fn guarded_resolver_blocks_dns_rebinding_while_allowing_explicit_loopback_and_proxy() {
        let public_base = Url::parse("https://api.example.invalid/v1/").unwrap();
        let resolver = GuardedResolver::new(&public_base, None, false);
        let loopback = [SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443)];
        let metadata = [SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            80,
        )];
        let public = [SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            443,
        )];
        assert!(
            resolver
                .check_resolved("api.example.invalid", &loopback)
                .is_err()
        );
        assert!(
            resolver
                .check_resolved("api.example.invalid", &metadata)
                .is_err()
        );
        assert!(resolver.check_resolved("api.example.invalid", &[]).is_err());
        assert!(
            resolver
                .check_resolved("api.example.invalid", &public)
                .is_ok()
        );

        let local_proxy = Url::parse("http://localhost:7890").unwrap();
        let proxied = GuardedResolver::new(&public_base, Some(&local_proxy), false);
        assert!(proxied.check_resolved("localhost", &loopback).is_ok());
        assert!(
            proxied
                .check_resolved("api.example.invalid", &loopback)
                .is_err()
        );
        assert!(proxied.check_resolved("localhost", &metadata).is_err());

        let local_base = Url::parse("http://localhost:11434/v1/").unwrap();
        let local_resolver = GuardedResolver::new(&local_base, None, false);
        assert!(
            local_resolver
                .check_resolved("localhost", &loopback)
                .is_ok()
        );
        assert!(
            local_resolver
                .check_resolved("localhost", &metadata)
                .is_err()
        );
    }
}
