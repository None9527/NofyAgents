//! Independent BFF reverse-proxy for serving a built Web frontend over loopback
//! with single-use launch tickets, `HttpOnly; SameSite=Strict` cookies, CSRF
//! verification, and a scoped upstream Bearer token forwarding HTTP and SSE to
//! `nofyd`. Never touches [`nofy_agent_host::auth::Authorizer`] internals.

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use base64::Engine;
use nofy_agent_host::HostError;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{VecDeque, hash_map::RandomState},
    hash::BuildHasher,
    io::Read,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const SESSION_COOKIE_NAME: &str = "nofy_session";
const CSRF_HEADER_NAME: &str = "x-nofy-csrf";
const MAX_SESSIONS: usize = 64;
const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const LOCAL_AUTH_BODY_LIMIT: usize = 16 * 1024;
const MAX_PROXY_REQUEST_BYTES: usize = 24 * 1024 * 1024;
const CSP_HEADER: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

/// Branchless constant-time comparison of two 32-byte digests.
/// Returns `1` when equal and `0` otherwise.
fn ct_eq_digest(a: &[u8; 32], b: &[u8; 32]) -> u8 {
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(*left ^ *right);
    }
    let mut folded = std::hint::black_box(diff);
    folded |= folded >> 4;
    folded |= folded >> 2;
    folded |= folded >> 1;
    std::hint::black_box((folded ^ 1) & 1)
}

/// Bound BFF development proxy ready to serve static assets and reverse-proxy
/// allowlisted conversation APIs (including SSE streams) to an upstream `nofyd`.
pub struct DevProxy {
    listener: TcpListener,
    router: Router,
    launch_ticket: Zeroizing<String>,
}

struct Origins {
    loopback: [String; 4],
    extra: Option<String>,
}

struct SessionRecord {
    id_digest: [u8; 32],
    csrf_token: Zeroizing<String>,
    csrf_digest: [u8; 32],
    expires_at: Instant,
}

struct SessionState {
    launch_ticket_digest: Option<[u8; 32]>,
    sessions: VecDeque<SessionRecord>,
}

struct SessionStore {
    state: Mutex<SessionState>,
    max_sessions: usize,
    ttl: Duration,
}

struct RequestGuard {
    origins: Origins,
    sessions: Arc<SessionStore>,
}

struct UpstreamState {
    client: reqwest::Client,
    base_url: String,
    bearer: Zeroizing<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapRequest {
    ticket: String,
}

impl SessionStore {
    fn new(launch_ticket: &str) -> Self {
        Self::with_limits(launch_ticket, MAX_SESSIONS, SESSION_TTL)
    }

    fn with_limits(launch_ticket: &str, max_sessions: usize, ttl: Duration) -> Self {
        let digest: [u8; 32] = Sha256::digest(launch_ticket.as_bytes()).into();
        Self {
            state: Mutex::new(SessionState {
                launch_ticket_digest: Some(digest),
                sessions: VecDeque::new(),
            }),
            max_sessions,
            ttl,
        }
    }

    fn prune_expired(state: &mut SessionState, now: Instant) {
        state.sessions.retain(|record| record.expires_at > now);
    }

    fn bootstrap(&self, candidate_ticket: &str) -> Result<(Zeroizing<String>, String), HostError> {
        if candidate_ticket.is_empty() || candidate_ticket.len() > 4096 {
            return Err(HostError::Unauthorized);
        }
        let candidate_digest: [u8; 32] = Sha256::digest(candidate_ticket.as_bytes()).into();
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("session store unavailable".into()))?;
        Self::prune_expired(&mut state, now);
        let Some(expected) = state.launch_ticket_digest else {
            return Err(HostError::Unauthorized);
        };
        if ct_eq_digest(&expected, &candidate_digest) != 1 {
            return Err(HostError::Unauthorized);
        }
        state.launch_ticket_digest = None;
        let session_id =
            random_token().map_err(|e| HostError::Unavailable(format!("entropy failed: {e}")))?;
        let csrf_token =
            random_token().map_err(|e| HostError::Unavailable(format!("entropy failed: {e}")))?;
        let csrf_public = (*csrf_token).clone();
        Self::insert_record(
            &mut state,
            self.max_sessions,
            self.ttl,
            now,
            &session_id,
            csrf_token,
        );
        Ok((session_id, csrf_public))
    }

    fn insert_record(
        state: &mut SessionState,
        max_sessions: usize,
        ttl: Duration,
        now: Instant,
        session_id: &str,
        csrf_token: Zeroizing<String>,
    ) {
        Self::prune_expired(state, now);
        while state.sessions.len() >= max_sessions {
            state.sessions.pop_front();
        }
        let id_digest: [u8; 32] = Sha256::digest(session_id.as_bytes()).into();
        let csrf_digest: [u8; 32] = Sha256::digest(csrf_token.as_bytes()).into();
        state.sessions.push_back(SessionRecord {
            id_digest,
            csrf_token,
            csrf_digest,
            expires_at: now + ttl,
        });
    }

    fn verify_session(&self, session_id: &str) -> Result<Option<(String, [u8; 32])>, HostError> {
        if session_id.is_empty() || session_id.len() > 4096 {
            return Ok(None);
        }
        let candidate_digest: [u8; 32] = Sha256::digest(session_id.as_bytes()).into();
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("session store unavailable".into()))?;
        Self::prune_expired(&mut state, now);
        let mut matched_index = None;
        for (index, record) in state.sessions.iter().enumerate() {
            if ct_eq_digest(&record.id_digest, &candidate_digest) == 1 {
                matched_index = Some(index);
            }
        }
        let Some(index) = matched_index else {
            return Ok(None);
        };
        if let Some(record) = state.sessions.get_mut(index) {
            record.expires_at = now + self.ttl;
            return Ok(Some(((*record.csrf_token).clone(), record.csrf_digest)));
        }
        Ok(None)
    }

    fn logout(&self, session_id: &str, csrf_header: Option<&str>) -> Result<(), HostError> {
        if session_id.is_empty() || session_id.len() > 4096 {
            return Err(HostError::Unauthorized);
        }
        let candidate_digest: [u8; 32] = Sha256::digest(session_id.as_bytes()).into();
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("session store unavailable".into()))?;
        Self::prune_expired(&mut state, now);
        let mut matched_index = None;
        for (index, record) in state.sessions.iter().enumerate() {
            if ct_eq_digest(&record.id_digest, &candidate_digest) == 1 {
                matched_index = Some(index);
            }
        }
        let Some(index) = matched_index else {
            return Err(HostError::Unauthorized);
        };
        let Some(record) = state.sessions.get(index) else {
            return Err(HostError::Unauthorized);
        };
        let Some(csrf) = csrf_header.filter(|value| !value.is_empty() && value.len() <= 4096)
        else {
            return Err(HostError::Forbidden);
        };
        let csrf_digest: [u8; 32] = Sha256::digest(csrf.as_bytes()).into();
        if ct_eq_digest(&record.csrf_digest, &csrf_digest) != 1 {
            return Err(HostError::Forbidden);
        }
        state.sessions.remove(index);
        Ok(())
    }
}

fn fill_csprng(output: &mut [u8; 32]) -> std::io::Result<()> {
    match std::fs::File::open("/dev/urandom") {
        Ok(mut file) => file.read_exact(output),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Non-Unix fallback (e.g., Windows): fresh threads seed std's
            // RandomState from the OS CSPRNG (BCryptGenRandom on Windows).
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let mut hasher = Sha256::new();
            for round in 0..2u64 {
                let seed_pair = std::thread::spawn(move || {
                    let state = RandomState::new();
                    (state.hash_one(round), state.hash_one(round ^ 0xa5a5_5a5a))
                })
                .join()
                .map_err(|_| std::io::Error::other("CSPRNG fallback thread failed"))?;
                hasher.update(seed_pair.0.to_le_bytes());
                hasher.update(seed_pair.1.to_le_bytes());
            }
            hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
            hasher.update(std::process::id().to_le_bytes());
            if let Ok(since_epoch) = SystemTime::now().duration_since(UNIX_EPOCH) {
                hasher.update(since_epoch.as_nanos().to_le_bytes());
            }
            let digest: [u8; 32] = hasher.finalize().into();
            output.copy_from_slice(&digest);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn random_token() -> std::io::Result<Zeroizing<String>> {
    let mut raw = Zeroizing::new([0u8; 32]);
    fill_csprng(&mut raw)?;
    Ok(Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_slice()),
    ))
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let mut found = None;
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            return None;
        };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some(candidate) = trimmed.strip_prefix("nofy_session=") {
                if candidate.is_empty() || found.is_some() {
                    return None;
                }
                found = Some(candidate.to_owned());
            }
        }
    }
    found
}

fn verify_csrf_header(headers: &HeaderMap, expected_digest: &[u8; 32]) -> bool {
    let Some(value) = headers
        .get(CSRF_HEADER_NAME)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 4096)
    else {
        return false;
    };
    let digest: [u8; 32] = Sha256::digest(value.as_bytes()).into();
    ct_eq_digest(expected_digest, &digest) == 1
}

fn validate_upstream(raw: &str) -> Result<String, Box<dyn std::error::Error>> {
    let parsed = url::Url::parse(raw)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("dev-proxy upstream must use http or https".into());
    }
    if parsed.host_str().is_none() {
        return Err("dev-proxy upstream requires a host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("dev-proxy upstream must not embed credentials".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("dev-proxy upstream must not contain query or fragment".into());
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return Err("dev-proxy upstream must be an origin without a path prefix".into());
    }
    Ok(parsed.origin().ascii_serialization())
}

/// Bind a standalone development BFF reverse proxy targeting `upstream` with
/// an explicit scoped Bearer token.
pub async fn bind(
    upstream: &str,
    upstream_token: Zeroizing<String>,
    dist: &Path,
    address: SocketAddr,
    extra_origin: Option<&str>,
) -> Result<DevProxy, Box<dyn std::error::Error>> {
    if !address.ip().is_loopback() && extra_origin.is_none() {
        return Err("--origin is required for a non-loopback dev-proxy listener".into());
    }
    let base_url = validate_upstream(upstream)?;
    if upstream_token.is_empty() {
        return Err("dev-proxy upstream Bearer token must not be empty".into());
    }
    let bearer = Zeroizing::new(format!("Bearer {}", upstream_token.as_str()));
    HeaderValue::from_str(bearer.as_str())
        .map_err(|_| "dev-proxy upstream Bearer token contains invalid header characters")?;

    let dist = tokio::fs::canonicalize(dist).await?;
    let index = tokio::fs::read(dist.join("index.html")).await?;
    std::str::from_utf8(&index)
        .map_err(|_| "development frontend index.html is not valid UTF-8")?;
    let listener = TcpListener::bind(address).await?;
    let address = listener.local_addr()?;
    let port = address.port();
    if let Some(origin) = extra_origin {
        let url = url::Url::parse(origin)?;
        if url.scheme() != "http"
            || url.origin().ascii_serialization() != origin
            || url.port_or_known_default() != Some(port)
        {
            return Err("--origin must be an HTTP origin matching the listener port".into());
        }
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let upstream_state = Arc::new(UpstreamState {
        client,
        base_url,
        bearer,
    });

    let launch_ticket = random_token()?;
    let sessions = Arc::new(SessionStore::new(&launch_ticket));
    let guard = Arc::new(RequestGuard {
        origins: Origins {
            loopback: [
                format!("http://127.0.0.1:{port}"),
                format!("http://[::1]:{port}"),
                format!("http://localhost:{port}"),
                if address.ip().is_loopback() {
                    format!("http://{address}")
                } else {
                    format!("http://127.0.0.1:{port}")
                },
            ],
            extra: extra_origin.map(str::to_owned),
        },
        sessions: sessions.clone(),
    });

    let local_routes = Router::new()
        .route("/healthz", get(healthz))
        .route("/local/bootstrap", post(local_bootstrap))
        .route("/local/session", get(local_session))
        .route("/local/logout", post(local_logout))
        .layer(DefaultBodyLimit::max(LOCAL_AUTH_BODY_LIMIT))
        .with_state(sessions);

    let proxy_routes = Router::new()
        .route("/api/{*rest}", any(proxy_api))
        .layer(DefaultBodyLimit::max(MAX_PROXY_REQUEST_BYTES))
        .with_state(upstream_state);

    let router = Router::new()
        .merge(local_routes)
        .merge(proxy_routes)
        .fallback_service(get(move |uri| static_file(dist.clone(), uri)))
        .layer(middleware::from_fn_with_state(guard, check_request));

    let display_origin = extra_origin
        .map(str::to_owned)
        .unwrap_or_else(|| format!("http://{address}"));
    eprintln!("Nofy dev-proxy listening on http://{address}");
    eprintln!(
        "Nofy Web launch URL: {display_origin}/#ticket={}",
        launch_ticket.as_str()
    );
    Ok(DevProxy {
        listener,
        router,
        launch_ticket,
    })
}

impl DevProxy {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn launch_ticket(&self) -> &str {
        self.launch_ticket.as_str()
    }

    pub async fn serve(self, shutdown: CancellationToken) -> std::io::Result<()> {
        axum::serve(
            self.listener,
            self.router
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
    }
}

async fn healthz() -> Response {
    let mut response = Json(json!({ "status": "ok" })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn local_bootstrap(
    State(sessions): State<Arc<SessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, HostError> {
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    if media_type != Some("application/json") {
        return Err(HostError::Invalid(
            "bootstrap request requires application/json".into(),
        ));
    }
    let request: BootstrapRequest = serde_json::from_slice(&body)
        .map_err(|_| HostError::Invalid("invalid bootstrap payload".into()))?;
    let (session_id, csrf_token) = sessions.bootstrap(&request.ticket)?;
    let cookie_value = format!(
        "{SESSION_COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/",
        session_id.as_str()
    );
    let cookie_header = HeaderValue::from_str(&cookie_value)
        .map_err(|_| HostError::Unavailable("invalid session cookie value".into()))?;
    let mut response = Json(json!({ "csrfToken": csrf_token })).into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, cookie_header);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn local_session(
    State(sessions): State<Arc<SessionStore>>,
    headers: HeaderMap,
) -> Result<Response, HostError> {
    let Some(session_id) = session_cookie(&headers) else {
        return Err(HostError::Unauthorized);
    };
    let Some((csrf_token, _)) = sessions.verify_session(&session_id)? else {
        return Err(HostError::Unauthorized);
    };
    let mut response = Json(json!({ "csrfToken": csrf_token })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn local_logout(
    State(sessions): State<Arc<SessionStore>>,
    headers: HeaderMap,
) -> Result<Response, HostError> {
    let Some(session_id) = session_cookie(&headers) else {
        return Err(HostError::Unauthorized);
    };
    let csrf = headers
        .get(CSRF_HEADER_NAME)
        .and_then(|value| value.to_str().ok());
    sessions.logout(&session_id, csrf)?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("nofy_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn build_upstream_url(
    upstream_base: &str,
    method: &Method,
    uri: &Uri,
) -> Result<url::Url, HostError> {
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .ok_or(HostError::NotFound)?;
    if !path_and_query.starts_with("/api/v1/")
        || path_and_query.contains('\\')
        || path_and_query.contains('#')
        || path_and_query.chars().any(char::is_control)
    {
        return Err(HostError::NotFound);
    }
    let target_url = format!("{upstream_base}{path_and_query}");
    let parsed = url::Url::parse(&target_url).map_err(|_| HostError::NotFound)?;
    if parsed.origin().ascii_serialization() != upstream_base
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != uri.path()
        || !conversation_route(method, parsed.path())
    {
        return Err(HostError::NotFound);
    }
    Ok(parsed)
}

async fn proxy_api(
    State(upstream): State<Arc<UpstreamState>>,
    request: Request,
) -> Result<Response, HostError> {
    let target_url = build_upstream_url(&upstream.base_url, request.method(), request.uri())?;
    let write = !matches!(*request.method(), Method::GET | Method::HEAD);
    let method = reqwest::Method::from_bytes(request.method().as_str().as_bytes())
        .map_err(|_| HostError::Invalid("unsupported HTTP method".into()))?;

    let mut forward = upstream
        .client
        .request(method, target_url)
        .header(header::AUTHORIZATION, upstream.bearer.as_str());

    for name in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(value) = request.headers().get(&name) {
            forward = forward.header(name, value);
        }
    }
    if let Some(last_event_id) = request.headers().get("last-event-id") {
        forward = forward.header("last-event-id", last_event_id);
    }

    let body_bytes = axum::body::to_bytes(request.into_body(), MAX_PROXY_REQUEST_BYTES)
        .await
        .map_err(|_| HostError::Invalid("request body exceeds proxy limit".into()))?;
    if !body_bytes.is_empty() {
        forward = forward.body(body_bytes);
    }

    let upstream_response = forward.send().await.map_err(|err| {
        if write && !err.is_connect() {
            HostError::Structured {
                code: nofy_protocol::ErrorCode::ResultUnconfirmed,
                message:
                    "upstream nofyd write response was interrupted; inspect the original receipt"
                        .into(),
                details: serde_json::json!({"origin":"transport","delivery":"unconfirmed"}),
            }
        } else {
            HostError::Unavailable("upstream nofyd request failed".into())
        }
    })?;

    let status = StatusCode::from_u16(upstream_response.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for name in [
        header::CONTENT_TYPE,
        header::CACHE_CONTROL,
        header::RETRY_AFTER,
    ] {
        if let Some(value) = upstream_response.headers().get(&name) {
            builder = builder.header(name, value.clone());
        }
    }
    let stream = upstream_response.bytes_stream();
    builder
        .body(Body::from_stream(stream))
        .map_err(|err| HostError::Unavailable(format!("failed to build proxy response: {err}")))
}

async fn check_request(
    State(guard): State<Arc<RequestGuard>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let Some(authority) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return with_security_headers(HostError::Forbidden.into_response());
    };
    let origin = format!("http://{authority}");
    if !(guard.origins.extra.as_deref() == Some(&origin)
        || peer.ip().to_canonical().is_loopback() && guard.origins.loopback.contains(&origin))
    {
        return with_security_headers(HostError::Forbidden.into_response());
    }
    let path = request.uri().path();
    let safe_method = matches!(*request.method(), Method::GET | Method::HEAD);
    if path.starts_with("/api/") || path.starts_with("/local/") {
        let request_origin = headers.get(header::ORIGIN);
        let same_origin = request_origin.is_some_and(|value| *value == origin);
        if (!same_origin && (request_origin.is_some() || !safe_method))
            || headers
                .get("sec-fetch-site")
                .is_some_and(|value| value != "same-origin" && value != "none")
        {
            return with_security_headers(HostError::Forbidden.into_response());
        }
    }
    if path.starts_with("/api/") {
        let Some(session_id) = session_cookie(headers) else {
            return with_security_headers(HostError::Unauthorized.into_response());
        };
        let verified = match guard.sessions.verify_session(&session_id) {
            Ok(Some(session)) => session,
            Ok(None) => return with_security_headers(HostError::Unauthorized.into_response()),
            Err(error) => return with_security_headers(error.into_response()),
        };
        if !safe_method && !verify_csrf_header(headers, &verified.1) {
            return with_security_headers(HostError::Forbidden.into_response());
        }
        if !conversation_route(request.method(), path) {
            return with_security_headers(HostError::NotFound.into_response());
        }
    }
    with_security_headers(next.run(request).await)
}

fn with_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER),
    );
    response
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_safe_route_segment(segment: &str) -> bool {
    if segment.is_empty() || segment == "." || segment == ".." {
        return false;
    }
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let (Some(hi), Some(lo)) = (bytes.next(), bytes.next()) else {
                return false;
            };
            let (Some(hi), Some(lo)) = (decode_hex_nibble(hi), decode_hex_nibble(lo)) else {
                return false;
            };
            let value = (hi << 4) | lo;
            if matches!(value, b'.' | b'/' | b'\\' | 0x00..=0x1f | 0x7f) {
                return false;
            }
            decoded.push(value);
        } else {
            if matches!(byte, b'/' | b'\\' | 0x00..=0x1f | 0x7f) {
                return false;
            }
            decoded.push(byte);
        }
    }
    decoded != b"." && decoded != b".."
}

fn conversation_route(method: &Method, path: &str) -> bool {
    let Some(path) = path.strip_prefix("/api/v1/") else {
        return false;
    };
    let segments: Vec<_> = path.split('/').collect();
    if segments
        .iter()
        .any(|segment| !is_safe_route_segment(segment))
    {
        return false;
    }
    matches!(
        (method, segments.as_slice()),
        (
            &Method::GET,
            ["protocol" | "sessions" | "runs" | "releases" | "packages"]
                | ["workspace", "changes"]
                | ["sessions" | "runs" | "releases", _]
                | ["runs", _, "wait" | "stream"]
                | ["packages", "repos"]
                | ["packages", _, _, _]
        ) | (
            &Method::POST,
            ["schema" | "runs"]
                | ["sessions", "send" | "branch"]
                | ["sessions", _, "mutate"]
                | ["runs", _, "inputs" | "control"]
                | ["packages", "init"]
                | ["packages", "repos", _]
                | ["packages", "repos", _, "publish"]
        )
    )
}

async fn static_file(dist: PathBuf, uri: Uri) -> Result<Response, HostError> {
    let path = match uri.path() {
        "/" | "/index.html" => "index.html",
        path if path.starts_with("/assets/") => {
            path.strip_prefix('/').ok_or(HostError::NotFound)?
        }
        _ => return Err(HostError::NotFound),
    };
    let relative = Path::new(path);
    if path.contains(['%', '\\'])
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(HostError::NotFound);
    }
    let file = tokio::fs::canonicalize(dist.join(relative))
        .await
        .map_err(|_| HostError::NotFound)?;
    if !nofy_fs::path::starts_with(&file, &dist) {
        return Err(HostError::NotFound);
    }
    let bytes = tokio::fs::read(file)
        .await
        .map_err(|_| HostError::NotFound)?;
    let mime = match relative.extension().and_then(|ext| ext.to_str()) {
        Some("html") if path == "index.html" => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        _ => return Err(HostError::NotFound),
    };
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_store_enforces_single_use_ticket_fifo_eviction_and_csrf_logout() {
        let store = SessionStore::with_limits("ticket-one", 2, Duration::from_secs(60));
        assert!(matches!(
            store.bootstrap("wrong"),
            Err(HostError::Unauthorized)
        ));
        let (sid1, csrf1) = store.bootstrap("ticket-one").unwrap();
        assert!(matches!(
            store.bootstrap("ticket-one"),
            Err(HostError::Unauthorized)
        ));
        assert_eq!(store.verify_session(&sid1).unwrap().unwrap().0, csrf1);

        {
            let mut state = store.state.lock().unwrap();
            let now = Instant::now();
            SessionStore::insert_record(
                &mut state,
                2,
                Duration::from_secs(60),
                now,
                "sid-2",
                Zeroizing::new("csrf-2".into()),
            );
            SessionStore::insert_record(
                &mut state,
                2,
                Duration::from_secs(60),
                now,
                "sid-3",
                Zeroizing::new("csrf-3".into()),
            );
        }
        assert!(store.verify_session(&sid1).unwrap().is_none());
        assert_eq!(store.verify_session("sid-2").unwrap().unwrap().0, "csrf-2");
        assert_eq!(store.verify_session("sid-3").unwrap().unwrap().0, "csrf-3");

        assert!(matches!(
            store.logout("sid-2", None),
            Err(HostError::Forbidden)
        ));
        assert!(matches!(
            store.logout("sid-2", Some("wrong")),
            Err(HostError::Forbidden)
        ));
        store.logout("sid-2", Some("csrf-2")).unwrap();
        assert!(store.verify_session("sid-2").unwrap().is_none());
    }

    #[test]
    fn conversation_route_allows_packages_and_blocks_traversal_and_retired_routes() {
        assert!(conversation_route(
            &Method::POST,
            "/api/v1/packages/repos/nofy"
        ));
        assert!(conversation_route(
            &Method::POST,
            "/api/v1/packages/repos/nofy/publish"
        ));
        assert!(!conversation_route(
            &Method::POST,
            "/api/v1/packages/repos/../publish"
        ));
        assert!(!conversation_route(
            &Method::GET,
            "/api/v1/packages/repos//publish"
        ));
        // Percent-encoded dot-segments, separators, null/control bytes, and malformed escapes
        // must be rejected before WHATWG URL parsing can collapse them onto forbidden routes.
        for bad in [
            "/api/v1/packages/%2e%2e/demo/%2e%2e",
            "/api/v1/packages/%2E%2e/demo/%2e%2E",
            "/api/v1/packages/.%2e/demo/%2e.",
            "/api/v1/releases/%2e%2e",
            "/api/v1/releases/%2e",
            "/api/v1/sessions/sess%2f1",
            "/api/v1/sessions/sess%2F1",
            "/api/v1/sessions/sess%5c1",
            "/api/v1/sessions/sess%5C1",
            "/api/v1/sessions/sess%00",
            "/api/v1/sessions/sess%0a",
            "/api/v1/sessions/sess%2",
            "/api/v1/sessions/sess%zz",
            "/api/v1/runs/run%2e%2e/wait",
        ] {
            assert!(
                !conversation_route(&Method::GET, bad),
                "encoded traversal or control segment must be blocked: {bad}"
            );
            let uri: Uri = bad.parse().unwrap();
            assert!(
                matches!(
                    build_upstream_url("http://127.0.0.1:7331", &Method::GET, &uri),
                    Err(HostError::NotFound)
                ),
                "build_upstream_url must reject {bad}"
            );
        }
        // Literal dots inside package versions or dotted identifiers remain allowed.
        assert!(conversation_route(
            &Method::GET,
            "/api/v1/packages/demo.repo/demo.pkg/1.2.3"
        ));
        let valid_uri: Uri = "/api/v1/packages/demo.repo/demo.pkg/1.2.3?include_source=true"
            .parse()
            .unwrap();
        let built = build_upstream_url("http://127.0.0.1:7331", &Method::GET, &valid_uri).unwrap();
        assert_eq!(
            built.as_str(),
            "http://127.0.0.1:7331/api/v1/packages/demo.repo/demo.pkg/1.2.3?include_source=true"
        );
        // Retired routes must not be forwarded.
        assert!(!conversation_route(&Method::GET, "/api/v1/composer/models"));
        assert!(!conversation_route(&Method::POST, "/api/v1/composer/model"));
        assert!(!conversation_route(&Method::GET, "/api/v1/access"));
        assert!(!conversation_route(&Method::GET, "/api/v1/systems"));
        assert!(!conversation_route(
            &Method::GET,
            "/api/v1/module-repositories"
        ));
    }

    #[test]
    fn conversation_route_allows_runs_and_sessions_and_blocks_privileged_routes() {
        assert!(conversation_route(&Method::GET, "/api/v1/protocol"));
        assert!(conversation_route(&Method::POST, "/api/v1/schema"));
        assert!(conversation_route(&Method::GET, "/api/v1/releases"));
        assert!(conversation_route(&Method::GET, "/api/v1/releases/rel-1"));
        assert!(conversation_route(
            &Method::GET,
            "/api/v1/workspace/changes"
        ));
        assert!(conversation_route(&Method::POST, "/api/v1/sessions/send"));
        assert!(conversation_route(&Method::POST, "/api/v1/sessions/branch"));
        assert!(conversation_route(
            &Method::POST,
            "/api/v1/sessions/sess-1/mutate"
        ));
        assert!(conversation_route(&Method::GET, "/api/v1/sessions/sess-1"));
        assert!(conversation_route(&Method::POST, "/api/v1/runs"));
        assert!(conversation_route(&Method::GET, "/api/v1/runs"));
        assert!(conversation_route(&Method::GET, "/api/v1/runs/r1"));
        assert!(conversation_route(&Method::GET, "/api/v1/runs/r1/wait"));
        assert!(conversation_route(&Method::GET, "/api/v1/runs/_/wait"));
        assert!(conversation_route(&Method::GET, "/api/v1/runs/r1/stream"));
        assert!(conversation_route(&Method::POST, "/api/v1/runs/r1/inputs"));
        assert!(conversation_route(&Method::POST, "/api/v1/runs/r1/control"));
        assert!(!conversation_route(
            &Method::GET,
            "/api/v1/sessions/../mutate"
        ));

        for (method, path) in [
            (Method::POST, "/api/v1/releases/deploy"),
            (Method::POST, "/api/v1/releases/check"),
            (Method::GET, "/api/v1/projects"),
            (Method::POST, "/api/v1/projects"),
            (Method::POST, "/api/v1/resources/inspect"),
            (Method::POST, "/api/v1/resources/apply"),
            (Method::POST, "/api/v1/policy/inspect"),
            (Method::POST, "/api/v1/policy/grants/g1/revoke"),
            (Method::GET, "/api/v1/credentials"),
            (Method::PUT, "/api/v1/credentials/k1"),
            (Method::DELETE, "/api/v1/credentials/k1"),
            (Method::POST, "/api/v1/packages/admin"),
            (Method::POST, "/api/v1/terminal"),
            (Method::POST, "/api/v1/evals"),
            (Method::POST, "/api/v1/gates"),
        ] {
            assert!(
                !conversation_route(&method, path),
                "privileged route {method} {path} must not be allowed"
            );
        }
    }

    #[test]
    fn session_cookie_rejects_duplicates_and_extracts_unique_value() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=1; nofy_session=abc123; foo=bar"),
        );
        assert_eq!(session_cookie(&headers).as_deref(), Some("abc123"));

        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("nofy_session=a; nofy_session=b"),
        );
        assert!(session_cookie(&headers).is_none());
    }

    #[test]
    fn static_file_containment_handles_windows_verbatim_and_plain_prefixes() {
        let win = nofy_fs::path::Syntax::Windows;
        assert!(win.starts_with(r"\\?\C:\app\dist\assets\main.js", r"C:\app\dist"));
        assert!(win.starts_with(r"C:\app\dist\index.html", r"\\?\c:\APP\DIST"));
        assert!(!win.starts_with(r"\\?\C:\app\dist-secret\index.html", r"C:\app\dist"));
    }

    #[test]
    fn validate_upstream_accepts_origin_and_rejects_paths_and_embedded_credentials() {
        assert_eq!(
            validate_upstream("http://127.0.0.1:7331").unwrap(),
            "http://127.0.0.1:7331"
        );
        assert_eq!(
            validate_upstream("https://nofyd.internal:8443/").unwrap(),
            "https://nofyd.internal:8443"
        );
        assert!(validate_upstream("http://user:pass@127.0.0.1:7331").is_err());
        assert!(validate_upstream("http://127.0.0.1:7331/prefix").is_err());
        assert!(validate_upstream("ftp://127.0.0.1:7331").is_err());
    }
}
