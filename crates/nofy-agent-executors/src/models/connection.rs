use crate::{
    models::{failure, invalid},
    transport::http::{
        CONNECT_TIMEOUT, ClientBuildError, ClientOptions, POOL_IDLE_TIMEOUT, build_client,
        validate_target_ip,
    },
};
use nofy_agent_runtime::{Error, credentials::CredentialProvider};
use reqwest::{
    Client, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, OnceCell, Semaphore};

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderCredential {
    pub reference: String,
    #[serde(default)]
    pub prefix: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointLimits {
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
}
fn yes() -> bool {
    true
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    #[serde(default = "yes")]
    pub system_roots: bool,
    #[serde(default)]
    pub roots_pem: Vec<String>,
    #[serde(default)]
    pub identity_ref: Option<String>,
}
impl Default for Tls {
    fn default() -> Self {
        Self {
            system_roots: true,
            roots_pem: Vec::new(),
            identity_ref: None,
        }
    }
}
fn timeout() -> u64 {
    120000
}
fn idle() -> u64 {
    30000
}
fn workers() -> usize {
    4
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub base_url: String,
    pub models: BTreeSet<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub header_credentials: BTreeMap<String, HeaderCredential>,
    #[serde(default)]
    pub api_key_ref: Option<String>,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    #[serde(default)]
    pub tls: Tls,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub allow_insecure_http: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_private_networks: bool,
    #[serde(default = "timeout")]
    pub timeout_ms: u64,
    #[serde(default = "idle")]
    pub idle_timeout_ms: u64,
    #[serde(default = "workers")]
    pub max_concurrency: usize,
    /// Endpoint-enforced per-physical-request guarantees, not token estimates.
    #[serde(default)]
    pub endpoint_limits: BTreeMap<String, EndpointLimits>,
    /// Optional capability supplied by a trusted endpoint/model declaration.
    /// It can restrict protocol image support, never invent it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoint_image_input: BTreeMap<String, bool>,
}
/// Resolved once at construction. V1 retains its historical identity and deadlines.
#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Lifecycle {
    pub total_ms: Option<u64>,
    pub connect_ms: u64,
    pub headers_ms: Option<u64>,
    pub first_body_ms: u64,
    pub idle_ms: u64,
}
impl Lifecycle {
    fn legacy(config: &Config) -> Self {
        Self {
            total_ms: Some(config.timeout_ms),
            connect_ms: (CONNECT_TIMEOUT.as_millis() as u64).min(config.timeout_ms),
            headers_ms: None,
            first_body_ms: config.idle_timeout_ms,
            idle_ms: config.idle_timeout_ms,
        }
    }
    pub(crate) fn resilient(raw: &serde_json::Value) -> Self {
        let duration = |key: &str, default| {
            raw.get(key)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(default)
        };
        let idle_ms = duration("idle_timeout_ms", 300_000);
        Self {
            total_ms: raw.get("timeout_ms").and_then(serde_json::Value::as_u64),
            connect_ms: duration("connect_timeout_ms", CONNECT_TIMEOUT.as_millis() as u64),
            headers_ms: Some(duration("headers_timeout_ms", 300_000)),
            first_body_ms: duration("first_body_timeout_ms", idle_ms),
            idle_ms,
        }
    }
}
pub(crate) struct Connection {
    pub config: Config,
    pub lifecycle: Lifecycle,
    pub resilient: bool,
    pub generation_policy: super::generation_effect::GenerationRoutePolicy,
    pub base: Url,
    proxy: Option<Url>,
    pub credentials: Arc<dyn CredentialProvider>,
    pub slots: Arc<Semaphore>,
    client: OnceCell<Client>,
    mtls_client: Mutex<Option<(String, Client)>>,
}
fn reference(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn header(name: &str) -> Result<HeaderName, Error> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| invalid("invalid model header name"))?;
    if matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "content-type"
            | "accept"
            | "proxy-authorization"
            | "x-nofy-physical-request-id"
            | "x-nofy-physical-route"
            | "x-nofy-request-digest"
            | "x-nofy-receipt-authority"
    ) {
        return Err(invalid("model transport owns framing headers"));
    }
    Ok(name)
}
impl Connection {
    pub fn new(config: Config, credentials: Arc<dyn CredentialProvider>) -> Result<Self, Error> {
        let lifecycle = Lifecycle::legacy(&config);
        Self::with_lifecycle(config, credentials, lifecycle, false)
    }
    pub(crate) fn with_lifecycle(
        mut config: Config,
        credentials: Arc<dyn CredentialProvider>,
        lifecycle: Lifecycle,
        resilient: bool,
    ) -> Result<Self, Error> {
        let base =
            Url::parse(&config.base_url).map_err(|_| invalid("invalid model connection URL"))?;
        if base.as_str() != config.base_url
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || !base.path().ends_with('/')
            || base.path().contains('%')
            || !(base.scheme() == "https"
                || (base.scheme() == "http" && config.allow_insecure_http))
        {
            return Err(invalid(
                "model connection requires a canonical HTTPS directory URL; plain HTTP requires explicit opt-in",
            ));
        }
        validate_target_ip(&base, config.allow_private_networks).map_err(|_| {
            invalid("model connection target IP is blocked by private/link-local network policy")
        })?;
        if !(1..=1024).contains(&config.models.len())
            || config
                .models
                .iter()
                .any(|m| m.trim().is_empty() || m.len() > 256)
            || config.headers.len()
                + config.header_credentials.len()
                + usize::from(config.api_key_ref.is_some())
                > 64
            || config.query.len() > 64
            || config
                .query
                .iter()
                .any(|(k, v)| k.is_empty() || k.len() > 256 || v.len() > 8192)
            || !(1..=32).contains(&config.max_concurrency)
            || (!resilient
                && (!(1..=600000).contains(&config.timeout_ms)
                    || !(1..=600000).contains(&config.idle_timeout_ms)))
            || [
                Some(lifecycle.connect_ms),
                lifecycle.headers_ms,
                Some(lifecycle.first_body_ms),
                Some(lifecycle.idle_ms),
                lifecycle.total_ms,
            ]
            .into_iter()
            .flatten()
            .any(|ms| !(1..=86_400_000).contains(&ms))
        {
            return Err(invalid("invalid model connection limits"));
        }
        let mut names = BTreeSet::new();
        for (name, value) in &config.headers {
            let name = header(name)?;
            if !names.insert(name.as_str().to_owned())
                || value.len() > 8192
                || HeaderValue::from_str(value).is_err()
            {
                return Err(invalid("invalid or duplicate model header"));
            }
            if matches!(name.as_str(), "authorization" | "x-api-key" | "api-key") {
                return Err(invalid("authentication must use a credential reference"));
            }
        }
        let mut normalized_credentials = BTreeMap::new();
        for (name, binding) in &config.header_credentials {
            let name = header(name)?;
            if !names.insert(name.as_str().to_owned())
                || !reference(&binding.reference)
                || binding.prefix.len() > 64
                || HeaderValue::from_str(&binding.prefix).is_err()
            {
                return Err(invalid("invalid or duplicate model credential binding"));
            }
            normalized_credentials.insert(name.as_str().to_owned(), binding.clone());
        }
        if let Some(api_key_ref) = config.api_key_ref.take() {
            let conflicts_auth = !names.insert("authorization".to_owned())
                || normalized_credentials.contains_key("x-api-key")
                || normalized_credentials.contains_key("api-key");
            if !reference(&api_key_ref) || conflicts_auth {
                return Err(invalid(
                    "invalid api_key_ref or conflicting authentication credential binding",
                ));
            }
            normalized_credentials.insert(
                "authorization".to_owned(),
                HeaderCredential {
                    reference: api_key_ref,
                    prefix: "Bearer ".into(),
                },
            );
        }
        config.header_credentials = normalized_credentials;
        if config.tls.roots_pem.len() > 32
            || config.tls.roots_pem.iter().map(String::len).sum::<usize>() > 1024 * 1024
            || config
                .tls
                .identity_ref
                .as_ref()
                .is_some_and(|r| !reference(r))
        {
            return Err(invalid("invalid explicit model TLS material"));
        }
        for pem in &config.tls.roots_pem {
            reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|_| invalid("invalid model root certificate"))?;
        }
        let proxy = if let Some(proxy) = &config.proxy_url {
            let url = Url::parse(proxy).map_err(|_| invalid("invalid explicit model proxy"))?;
            if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid(
                    "model proxy must not contain credentials, query or fragment",
                ));
            }
            validate_target_ip(&url, config.allow_private_networks).map_err(|_| {
                invalid("model proxy IP is blocked by private/link-local network policy")
            })?;
            Some(url)
        } else {
            None
        };
        if config.endpoint_limits.iter().any(|(name, limit)| {
            !config.models.contains(name)
                || limit.max_input_tokens == 0
                || limit.max_output_tokens == 0
                || limit.max_input_tokens > u64::MAX / 8
                || limit.max_output_tokens > u64::MAX / 8
        }) {
            return Err(invalid("invalid endpoint-enforced model limits"));
        }
        if config
            .endpoint_image_input
            .keys()
            .any(|name| !config.models.contains(name))
        {
            return Err(invalid(
                "endpoint image capability refers to undeclared model",
            ));
        }
        Ok(Self {
            slots: Arc::new(Semaphore::new(config.max_concurrency)),
            config,
            lifecycle,
            resilient,
            generation_policy: Default::default(),
            base,
            proxy,
            credentials,
            client: OnceCell::new(),
            mtls_client: Mutex::new(None),
        })
    }
    pub fn endpoint(&self, path: &str) -> Result<Url, Error> {
        if path.is_empty()
            || path.len() > 2048
            || path.starts_with('/')
            || path.contains(['?', '#', '\\', '%'])
            || path.split('/').any(|segment| matches!(segment, "." | ".."))
        {
            return Err(failure("endpoint_escape"));
        }
        let mut url = self
            .base
            .join(path)
            .map_err(|_| failure("endpoint_escape"))?;
        if url.origin() != self.base.origin()
            || !url.path().starts_with(self.base.path())
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(failure("endpoint_escape"));
        }
        if !self.config.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&self.config.query);
        }
        Ok(url)
    }
    async fn credential(&self, reference: &str) -> Result<String, Error> {
        self.credentials
            .resolve(reference)
            .await
            .map_err(|_| failure("credential_unavailable"))?
            .filter(|v| !v.trim().is_empty() && v.len() <= 1024 * 1024)
            .ok_or_else(|| failure("credential_unavailable"))
    }
    fn build_client(
        config: &Config,
        lifecycle: Lifecycle,
        resilient: bool,
        base: &Url,
        proxy: Option<&Url>,
        identity_pem: Option<&str>,
    ) -> Result<Client, Error> {
        let options = ClientOptions {
            base,
            allow_private_networks: config.allow_private_networks,
            // The legacy contract keeps the old HTTP timeout. V2 uses a single
            // optional outer deadline and per-phase network waits.
            timeout: if resilient {
                None
            } else {
                lifecycle.total_ms.map(Duration::from_millis)
            },
            connect_timeout: Duration::from_millis(lifecycle.connect_ms),
            pool_idle_timeout: POOL_IDLE_TIMEOUT,
            pool_max_idle_per_host: Some(config.max_concurrency),
            // Runtime owns explicit dispatches; no invisible HTTP-layer retry.
            no_retry: true,
            tls_built_in_root_certs: Some(config.tls.system_roots),
            proxy_url: proxy,
            roots_pem: &config.tls.roots_pem,
            identity_pem,
        };
        build_client(&options).map_err(|error| match error {
            ClientBuildError::Proxy => failure("proxy"),
            ClientBuildError::RootCertificate => failure("root_certificate"),
            ClientBuildError::ClientIdentity => failure("client_identity"),
            ClientBuildError::Client => failure("http_client"),
        })
    }
    async fn headers(&self) -> Result<HeaderMap, Error> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.config.headers {
            headers.insert(
                header(name)?,
                HeaderValue::from_str(value).map_err(|_| failure("header"))?,
            );
        }
        for (name, binding) in &self.config.header_credentials {
            let value = self.credential(&binding.reference).await?;
            if value.len() + binding.prefix.len() > 16384 {
                return Err(failure("credential_header_limit"));
            }
            let mut value = HeaderValue::from_str(&format!("{}{value}", binding.prefix))
                .map_err(|_| failure("credential_header"))?;
            value.set_sensitive(true);
            headers.insert(header(name)?, value);
        }
        Ok(headers)
    }
    async fn cached_client(&self) -> Result<Client, Error> {
        if let Some(reference) = &self.config.tls.identity_ref {
            let identity = self.credential(reference).await?;
            let digest = nofy_agent_runtime::system::content_digest(&identity)?;
            {
                let guard = self.mtls_client.lock().await;
                if let Some((cached_digest, client)) = guard.as_ref()
                    && cached_digest == &digest
                {
                    return Ok(client.clone());
                }
            }
            let config = self.config.clone();
            let lifecycle = self.lifecycle;
            let resilient = self.resilient;
            let base = self.base.clone();
            let proxy = self.proxy.clone();
            let client = tokio::task::spawn_blocking(move || {
                Self::build_client(
                    &config,
                    lifecycle,
                    resilient,
                    &base,
                    proxy.as_ref(),
                    Some(&identity),
                )
            })
            .await
            .map_err(|_| failure("http_client"))??;
            let mut guard = self.mtls_client.lock().await;
            *guard = Some((digest, client.clone()));
            return Ok(client);
        }
        self.client
            .get_or_try_init(|| async {
                let config = self.config.clone();
                let lifecycle = self.lifecycle;
                let resilient = self.resilient;
                let base = self.base.clone();
                let proxy = self.proxy.clone();
                tokio::task::spawn_blocking(move || {
                    Self::build_client(&config, lifecycle, resilient, &base, proxy.as_ref(), None)
                })
                .await
                .map_err(|_| failure("http_client"))?
            })
            .await
            .cloned()
    }
    pub async fn client(&self) -> Result<(Client, HeaderMap), Error> {
        validate_target_ip(&self.base, self.config.allow_private_networks)
            .map_err(|_| failure("ssrf_blocked"))?;
        if let Some(proxy) = &self.proxy {
            validate_target_ip(proxy, self.config.allow_private_networks)
                .map_err(|_| failure("ssrf_blocked"))?;
        }
        let headers = self.headers().await?;
        let client = self.cached_client().await?;
        Ok((client, headers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RotatingCredentials {
        reads: AtomicUsize,
        token: std::sync::Mutex<String>,
    }

    #[async_trait::async_trait]
    impl CredentialProvider for RotatingCredentials {
        fn identity(&self) -> &str {
            "test-authority"
        }
        async fn resolve(&self, _: &str) -> Result<Option<String>, Error> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(Some(
                self.token.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            ))
        }
    }

    #[tokio::test]
    async fn client_is_lazily_cached_while_header_credentials_resolve_fresh() {
        let credentials = Arc::new(RotatingCredentials {
            reads: AtomicUsize::new(0),
            token: std::sync::Mutex::new("token-one".into()),
        });
        let config = Config {
            base_url: "http://127.0.0.1:9/v1/".into(),
            models: BTreeSet::from(["m".into()]),
            headers: BTreeMap::new(),
            header_credentials: BTreeMap::from([(
                "authorization".into(),
                HeaderCredential {
                    reference: "API_KEY".into(),
                    prefix: "Bearer ".into(),
                },
            )]),
            api_key_ref: None,
            query: BTreeMap::new(),
            tls: Tls::default(),
            proxy_url: None,
            allow_insecure_http: true,
            allow_private_networks: false,
            timeout_ms: 5000,
            idle_timeout_ms: 1000,
            max_concurrency: 4,
            endpoint_limits: BTreeMap::new(),
            endpoint_image_input: BTreeMap::new(),
        };
        let connection = Connection::new(config, credentials.clone()).unwrap();
        assert!(!connection.client.initialized());
        let (_, first_headers) = connection.client().await.unwrap();
        assert!(connection.client.initialized());
        assert_eq!(first_headers["authorization"], "Bearer token-one");
        *credentials.token.lock().unwrap() = "token-two".into();
        let (_, second_headers) = connection.client().await.unwrap();
        assert_eq!(second_headers["authorization"], "Bearer token-two");
        assert_eq!(credentials.reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn api_key_ref_resolves_bearer_and_rejects_conflicting_authorization() {
        let credentials = Arc::new(RotatingCredentials {
            reads: AtomicUsize::new(0),
            token: std::sync::Mutex::new("secret-a".into()),
        });
        let config = Config {
            base_url: "http://127.0.0.1:9/v1/".into(),
            models: BTreeSet::from(["m".into()]),
            headers: BTreeMap::new(),
            header_credentials: BTreeMap::new(),
            api_key_ref: Some("LLM_API_KEY".into()),
            query: BTreeMap::new(),
            tls: Tls::default(),
            proxy_url: None,
            allow_insecure_http: true,
            allow_private_networks: false,
            timeout_ms: 5000,
            idle_timeout_ms: 1000,
            max_concurrency: 4,
            endpoint_limits: BTreeMap::new(),
            endpoint_image_input: BTreeMap::new(),
        };
        let connection = Connection::new(config.clone(), credentials.clone()).unwrap();
        let (_, first_headers) = connection.client().await.unwrap();
        assert_eq!(first_headers["authorization"], "Bearer secret-a");
        *credentials.token.lock().unwrap() = "secret-b".into();
        let (_, second_headers) = connection.client().await.unwrap();
        assert_eq!(second_headers["authorization"], "Bearer secret-b");

        let mut conflicting_x_api = config.clone();
        conflicting_x_api.header_credentials.insert(
            "x-api-key".into(),
            HeaderCredential {
                reference: "ANTHROPIC_KEY".into(),
                prefix: String::new(),
            },
        );
        assert!(Connection::new(conflicting_x_api, credentials.clone()).is_err());

        let mut equivalent = config.clone();
        equivalent.api_key_ref = None;
        equivalent.header_credentials.insert(
            "Authorization".into(),
            HeaderCredential {
                reference: "LLM_API_KEY".into(),
                prefix: "Bearer ".into(),
            },
        );
        let c1 = Connection::new(config.clone(), credentials.clone()).unwrap();
        let c2 = Connection::new(equivalent, credentials.clone()).unwrap();
        assert_eq!(
            nofy_agent_runtime::system::content_digest(&c1.config).unwrap(),
            nofy_agent_runtime::system::content_digest(&c2.config).unwrap()
        );

        let mut conflicting = config;
        conflicting.header_credentials.insert(
            "authorization".into(),
            HeaderCredential {
                reference: "OTHER_KEY".into(),
                prefix: "Bearer ".into(),
            },
        );
        assert!(Connection::new(conflicting, credentials.clone()).is_err());
    }

    #[test]
    fn model_connection_blocks_ssrf_and_private_ips_unless_explicitly_allowed() {
        let credentials = Arc::new(RotatingCredentials {
            reads: AtomicUsize::new(0),
            token: std::sync::Mutex::new("secret".into()),
        });
        let base_config = |url: &str, allow_private_networks: bool| Config {
            base_url: url.into(),
            models: BTreeSet::from(["m".into()]),
            headers: BTreeMap::new(),
            header_credentials: BTreeMap::new(),
            api_key_ref: None,
            query: BTreeMap::new(),
            tls: Tls::default(),
            proxy_url: None,
            allow_insecure_http: true,
            allow_private_networks,
            timeout_ms: 5000,
            idle_timeout_ms: 1000,
            max_concurrency: 4,
            endpoint_limits: BTreeMap::new(),
            endpoint_image_input: BTreeMap::new(),
        };
        for blocked in [
            "http://169.254.169.254/latest/",
            "https://10.0.0.1/v1/",
            "https://192.168.1.50/v1/",
            "https://[::ffff:a9fe:a9fe]/v1/",
            "https://[fe80::1]/v1/",
        ] {
            assert!(
                Connection::new(base_config(blocked, false), credentials.clone()).is_err(),
                "{blocked} must be blocked by default"
            );
            assert!(
                Connection::new(base_config(blocked, true), credentials.clone()).is_ok(),
                "{blocked} should succeed when allow_private_networks is explicitly enabled"
            );
        }
        // Loopback remains allowed for local models (when allow_insecure_http or https).
        assert!(
            Connection::new(
                base_config("http://127.0.0.1:11434/v1/", false),
                credentials.clone()
            )
            .is_ok()
        );
        // Private/metadata proxy URLs are blocked unless allow_private_networks is enabled.
        let mut bad_proxy = base_config("https://api.example.invalid/v1/", false);
        bad_proxy.proxy_url = Some("http://169.254.169.254:80".into());
        assert!(Connection::new(bad_proxy, credentials.clone()).is_err());

        let mut local_proxy = base_config("https://api.example.invalid/v1/", false);
        local_proxy.proxy_url = Some("http://127.0.0.1:7890".into());
        assert!(Connection::new(local_proxy, credentials).is_ok());
    }
}
