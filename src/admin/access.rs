use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::{Host, Url};

use crate::{
    confirmation::{Notice, notice},
    history::Actor,
    input::{normalize_host, request_host_port},
    rate_limit::{
        AttemptLimiter, ClientKey, MalformedRequests, RateLimit, Reserve, TrustedProxies,
    },
};

use super::{AppState, Problem};

const HTTPS_SESSION_COOKIE: &str = "__Host-shortcircuit_session";
/// Loopback HTTP origins add the admin port, because browsers share cookies across the ports of
/// one host, so two local instances would otherwise overwrite each other's session.
const HTTP_SESSION_COOKIE: &str = "shortcircuit_session";
const CSRF_HEADER: &str = "x-csrf-token";
const LOGIN_PATH: &str = "/api/v1/auth/login";
/// The backup download form, which carries its CSRF token in the body.
const BACKUP_FORM_PATH: &str = "/api/v1/system/backup";
/// Failed setup and recovery attempts per minute across all clients.
const BOOTSTRAP_CEILING: u32 = 600;
/// Sign-in, setup, and recovery have their own budgets instead of the API budget.
const ENTRY_PATHS: [&str; 3] = [LOGIN_PATH, "/api/v1/auth/setup", "/api/v1/auth/recover"];
const SESSION_BUDGET_DOMAIN: &[u8] = b"shortcircuit/api-budget/session/v1\0";
const DEFAULT_SHORTCODE_LENGTH: usize = 10;
pub(super) const MAX_SHORTCODE_LENGTH: usize = 32;

pub struct AdminConfig {
    origin: String,
    host: String,
    port: u16,
    default_port: u16,
    secure: bool,
    cookie_name: String,
    pub(super) local_port: u16,
    pub(super) shortcode_length: usize,
    proxies: TrustedProxies,
    pub(super) entry_limit: RateLimit,
    pub(super) sensitive_limit: RateLimit,
    pub(super) api_limit: RateLimit,
    /// The budget of admin API requests without valid credentials. The listener also charges
    /// request heads that the HTTP parser refuses to it.
    pub(super) unauthenticated: Arc<AttemptLimiter>,
}

fn unauthenticated_budget(limit: RateLimit) -> Arc<AttemptLimiter> {
    Arc::new(
        AttemptLimiter::with_limit("api_unauthenticated", limit).with_reserve(Reserve::REQUESTS),
    )
}

impl AdminConfig {
    pub fn new(origin: &str, local_port: u16) -> Result<Self, &'static str> {
        let url = Url::parse(origin).map_err(|_| "invalid ADMIN_ORIGIN")?;
        if url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("ADMIN_ORIGIN must be a bare HTTP or HTTPS origin");
        }
        let secure = match url.scheme() {
            "https" => true,
            "http" if is_loopback(&url) => false,
            _ => return Err("ADMIN_ORIGIN requires HTTPS outside loopback"),
        };
        let host = url
            .host_str()
            .and_then(normalize_host)
            .ok_or("invalid admin host")?;
        let default_port = if secure { 443 } else { 80 };
        let port = url.port().unwrap_or(default_port);
        let cookie_name = if secure {
            HTTPS_SESSION_COOKIE.to_owned()
        } else {
            format!("{HTTP_SESSION_COOKIE}_{port}")
        };
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            host,
            port,
            default_port,
            secure,
            cookie_name,
            local_port,
            shortcode_length: DEFAULT_SHORTCODE_LENGTH,
            proxies: TrustedProxies::default(),
            entry_limit: RateLimit::PASSWORD_DEFAULT,
            sensitive_limit: RateLimit::SENSITIVE_DEFAULT,
            api_limit: RateLimit::ADMIN_DEFAULT,
            unauthenticated: unauthenticated_budget(RateLimit::ADMIN_DEFAULT),
        })
    }

    pub fn with_access_controls(
        mut self,
        proxies: TrustedProxies,
        entry_limit: RateLimit,
        sensitive_limit: RateLimit,
        api_limit: RateLimit,
    ) -> Self {
        self.proxies = proxies;
        self.entry_limit = entry_limit;
        self.sensitive_limit = sensitive_limit;
        self.api_limit = api_limit;
        self.unauthenticated = unauthenticated_budget(api_limit);
        self
    }

    /// The charge for request heads that the admin listener's HTTP parser refuses. They count
    /// toward the unauthenticated API budget of their client, like malformed credentials.
    pub fn malformed_requests(&self) -> MalformedRequests {
        MalformedRequests::new(self.unauthenticated.clone(), self.proxies.clone())
    }

    /// Setup and recovery: the per-client part of the sign-in budget, and a generous process
    /// ceiling of failed attempts that bounds database work, not guessing.
    pub(super) fn bootstrap_limit(&self) -> RateLimit {
        let per_peer = self.entry_limit.per_peer();
        RateLimit::new(per_peer, per_peer.max(BOOTSTRAP_CEILING)).unwrap_or(self.entry_limit)
    }

    pub fn with_shortcode_length(mut self, length: usize) -> Result<Self, &'static str> {
        if !(8..=MAX_SHORTCODE_LENGTH).contains(&length) {
            return Err("SHORTCODE_LENGTH must be an integer from 8 to 32");
        }
        self.shortcode_length = length;
        Ok(self)
    }

    fn cookie_name(&self) -> &str {
        &self.cookie_name
    }

    pub(super) fn cookie(&self, token: &str, ttl: u32) -> HeaderValue {
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={ttl}{secure}",
            self.cookie_name()
        ))
        .expect("session tokens contain ASCII hexadecimal characters")
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    }
}

#[derive(Clone)]
pub(super) struct BrowserToken(pub(super) String);

#[derive(Clone)]
pub(super) struct LinkAccess {
    pub(super) host: Option<String>,
    pub(super) actor: Actor,
    /// Browser sessions and keys with the analytics scope may read link traffic.
    pub(super) analytics: bool,
}

pub(super) async fn admin_host(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, Problem> {
    if !is_admin_host(&state, &request) {
        report_other_address(&state);
        // API clients keep the JSON problem; browsers get a page that explains the 404.
        if is_api_path(&request) {
            return Err(Problem(StatusCode::NOT_FOUND, "not_found"));
        }
        return Ok(other_address(&request));
    }
    Ok(next.run(request).await)
}

/// Unrouted paths stay a bare `404` on the configured address and for API paths. Other paths
/// at another address get the same explanation as routed ones.
pub(super) async fn unrouted(state: AppState, request: Request) -> Response {
    if is_admin_host(&state, &request) || is_api_path(&request) {
        return StatusCode::NOT_FOUND.into_response();
    }
    report_other_address(&state);
    other_address(&request)
}

fn is_admin_host(state: &AppState, request: &Request) -> bool {
    request_host_port(request.uri(), request.headers()).is_some_and(|(host, port)| {
        host == state.config.host && port.unwrap_or(state.config.default_port) == state.config.port
    })
}

fn is_api_path(request: &Request) -> bool {
    let path = request.uri().path();
    path == "/api" || path.starts_with("/api/")
}

/// Explains the most common installation mistake once per process. Only the log names the
/// expected origin; the response never does.
fn report_other_address(state: &AppState) {
    static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::info!(
            expected = %state.config.origin,
            "a request used an address other than ADMIN_ORIGIN; open the configured address"
        );
    }
}

/// A static page without scripts that names no address, host, or version. HEAD stays bodiless.
fn other_address(request: &Request) -> Response {
    let language = request
        .headers()
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok());
    notice(
        request.method(),
        StatusCode::NOT_FOUND,
        Notice::AdminAddress,
        language,
    )
}

pub(super) async fn entry_access(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, Problem> {
    require_origin(request.headers(), &state.config)?;
    let client = state.config.proxies.client_key(&request);
    let path = request.uri().path();
    let bootstrap = match path {
        LOGIN_PATH => None,
        "/api/v1/auth/setup" => Some("setup"),
        _ => Some("recovery"),
    };
    let limiter = if bootstrap.is_some() {
        &state.bootstrap_attempts
    } else {
        &state.attempts
    };
    let attempt = limiter.begin(client).map_err(rate_error)?;
    // Without a pending CLI token of that kind, no setup or recovery can succeed, so the
    // request is refused without reading the body, checking the token, or auditing it.
    if let Some(kind) = bootstrap
        && !pending_bootstrap(&state, kind).await?
    {
        return Err(Problem::unauthorized());
    }
    let response = next.run(request).await;
    // A success, or a refusal before verification because every password worker was busy,
    // leaves the shared ceiling. Every other outcome stays charged.
    if response.status().is_success() {
        // A success also marks the client as known, which keeps its reserve apart from other
        // clients in its network.
        let known = attempt.succeed();
        if bootstrap.is_none() && !known {
            notify_sign_in(&state).await;
        }
    } else if response.status() == StatusCode::TOO_MANY_REQUESTS {
        attempt.release();
    }
    Ok(response)
}

/// Queues a `sign_in` notification for a sign-in from a client key that has not signed in
/// successfully within the known-client lifetime of this process. The event is opt-in and names
/// neither the client nor the account.
async fn notify_sign_in(state: &AppState) {
    let Some(notifier) = &state.notifications else {
        return;
    };
    let mut nonce = [0; 16];
    if getrandom::fill(&mut nonce).is_err()
        || notifier
            .record(
                &state.pool,
                crate::notifications::Event::SignIn {
                    nonce: u128::from_be_bytes(nonce),
                },
            )
            .await
            .is_err()
    {
        tracing::warn!("could not queue a sign-in notification");
    }
}

async fn pending_bootstrap(state: &AppState, kind: &str) -> Result<bool, Problem> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_bootstrap WHERE kind = ? AND expires_at > unixepoch())",
    )
    .bind(kind)
    .fetch_one(&state.pool)
    .await
    .map_err(|_| Problem::unavailable())
}

/// Marks a response whose request was charged to the budget of its session or API key.
#[derive(Clone, Copy)]
pub(super) struct ApiCharged;

/// Requests without credentials are charged to the unauthenticated budget before routing.
/// Requests with a session cookie or an `Authorization` header are charged after
/// authentication to the budget of that session or key, so an unauthenticated flood from the
/// same address cannot block them. If their credentials are not accepted, they count as
/// unauthenticated afterwards, and a response without side effects becomes `429`.
pub(super) async fn api_limit(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, Problem> {
    let path = request.uri().path();
    if !path.starts_with("/api/v1/") || ENTRY_PATHS.contains(&path) {
        return Ok(next.run(request).await);
    }
    let client = state.config.proxies.client_key(&request);
    match credentials(request.headers(), &state.config) {
        Credentials::None | Credentials::Malformed => {
            // Credentials that cannot be valid are refused without a lookup; they count as
            // unauthenticated before routing.
            state.api_attempts.allow(client).map_err(rate_error)?;
            return Ok(next.run(request).await);
        }
        Credentials::WellFormed => {}
    }
    let read_only = matches!(*request.method(), Method::GET | Method::HEAD);
    let response = next.run(request).await;
    if response.extensions().get::<ApiCharged>().is_some() {
        return Ok(response);
    }
    match state.api_attempts.allow(client) {
        Err(status)
            if read_only
                || matches!(
                    response.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
        {
            Err(rate_error(status))
        }
        _ => Ok(response),
    }
}

enum Credentials {
    None,
    Malformed,
    WellFormed,
}

/// Classifies the credentials of a request by format only: a session cookie must be 64
/// lowercase hexadecimal characters, and a bearer token `<id>.<64 lowercase hex>` with a
/// canonical positive ID. A request with both or with repeated fields is malformed.
fn credentials(headers: &HeaderMap, config: &AdminConfig) -> Credentials {
    let mut cookies = Vec::new();
    for field in headers.get_all(header::COOKIE) {
        let Ok(value) = field.to_str() else {
            return Credentials::Malformed;
        };
        cookies.extend(value.split(';').filter_map(|item| {
            item.trim()
                .split_once('=')
                .filter(|(name, _)| *name == config.cookie_name())
                .map(|(_, secret)| secret)
        }));
    }
    let mut authorization = headers.get_all(header::AUTHORIZATION).iter();
    let bearer = authorization.next();
    if authorization.next().is_some() {
        return Credentials::Malformed;
    }
    match (cookies.as_slice(), bearer) {
        ([], None) => Credentials::None,
        ([secret], None) if lowercase_hex_secret(secret) => Credentials::WellFormed,
        ([], Some(value)) if well_formed_bearer(value) => Credentials::WellFormed,
        _ => Credentials::Malformed,
    }
}

fn lowercase_hex_secret(secret: &str) -> bool {
    secret.len() == 64
        && secret
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn well_formed_bearer(value: &HeaderValue) -> bool {
    let Some((scheme, token)) = value.to_str().ok().and_then(|value| value.split_once(' ')) else {
        return false;
    };
    let Some((id, secret)) = token.split_once('.') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && id
            .parse::<i64>()
            .is_ok_and(|parsed| parsed > 0 && parsed.to_string() == id)
        && lowercase_hex_secret(secret)
}

/// Charges one request to the API budget of an authenticated session.
pub(super) fn charge_session(state: &AppState, token: &str) -> Result<ApiCharged, Problem> {
    let digest = Sha256::new()
        .chain_update(SESSION_BUDGET_DOMAIN)
        .chain_update(token.as_bytes())
        .finalize();
    let mut prefix = [0; 16];
    prefix.copy_from_slice(&digest[..16]);
    charge(state, ClientKey::Session(u128::from_be_bytes(prefix)))
}

fn charge(state: &AppState, credential: ClientKey) -> Result<ApiCharged, Problem> {
    state
        .api_credentials
        .allow(credential)
        .map(|()| ApiCharged)
        .map_err(rate_error)
}

/// Marks a response as charged to an authenticated budget.
pub(super) fn charged(mut response: Response) -> Response {
    response.extensions_mut().insert(ApiCharged);
    response
}

/// Runs the rest of an authenticated request and marks its response, including refusals.
async fn authenticated(
    charge: Result<ApiCharged, Problem>,
    request: Result<Request, Problem>,
    next: Next,
) -> Response {
    let response = match (charge, request) {
        (Err(problem), _) | (Ok(_), Err(problem)) => problem.into_response(),
        (Ok(_), Ok(request)) => next.run(request).await,
    };
    charged(response)
}

pub(super) async fn browser_access(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, Problem> {
    if request.headers().contains_key(header::AUTHORIZATION) {
        return Err(Problem::unauthorized());
    }
    let token =
        session_token(request.headers(), &state.config)?.ok_or_else(Problem::unauthorized)?;
    let session = state.auth.session(&token).await?;
    let budget = charge_session(&state, &token);
    let request = authorize_browser(&state, request, token, session);
    Ok(authenticated(budget, request, next).await)
}

fn authorize_browser(
    state: &AppState,
    mut request: Request,
    token: String,
    session: crate::auth::Session,
) -> Result<Request, Problem> {
    let path = request.uri().path();
    if request.method() == Method::POST && path == BACKUP_FORM_PATH {
        // A native form cannot send the CSRF header; the handler checks the token from the
        // form body. Under `Referrer-Policy: no-referrer` browsers send `Origin: null` for a
        // form, so that counts only together with `Sec-Fetch-Site: same-origin`.
        require_form_origin(request.headers(), &state.config)?;
    } else {
        require_csrf(&request, &state.config, &session.csrf)?;
    }
    if request.method() == Method::POST
        && (matches!(
            path,
            "/api/v1/auth/password"
                | "/api/v1/keys"
                | "/api/v1/system/backup/authorize"
                | "/api/v1/system/restore/authorize"
                | "/api/v1/settings/operations/authorize"
        ) || (path.starts_with("/api/v1/keys/") && path.ends_with("/rotate")))
    {
        state
            .sensitive_attempts
            .allow(state.config.proxies.client_key(&request))
            .map_err(rate_error)?;
    }
    request.extensions_mut().insert(BrowserToken(token));
    request
        .extensions_mut()
        .insert(Actor::Admin(session.username));
    Ok(request)
}

pub(super) async fn link_access(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, Problem> {
    let cookie = session_token(request.headers(), &state.config)?;
    let bearer =
        single_header(request.headers(), header::AUTHORIZATION.as_str())?.map(str::to_owned);
    match (cookie, bearer) {
        (Some(token), None) => {
            let session = state.auth.session(&token).await?;
            let budget = charge_session(&state, &token);
            let request = require_csrf(&request, &state.config, &session.csrf)
                .map(|()| with_link_access(request, None, Actor::Admin(session.username), true));
            Ok(authenticated(budget, request, next).await)
        }
        (None, Some(value)) => {
            let key = bearer_key(&state, &value).await?;
            let budget = charge(&state, ClientKey::ApiKey(key.id));
            let scope = match *request.method() {
                Method::GET | Method::HEAD => Ok("read"),
                // The policy simulator only evaluates a draft against saved data.
                Method::POST if is_simulation(request.uri().path()) => Ok("read"),
                Method::POST | Method::PATCH => Ok("write"),
                Method::DELETE => Ok("delete"),
                _ => Err(Problem(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method_not_allowed",
                )),
            };
            let request = scope
                .and_then(|scope| {
                    key.allows(scope)
                        .then_some(())
                        .ok_or(Problem(StatusCode::FORBIDDEN, "insufficient_scope"))
                })
                .map(|()| {
                    let analytics = key.allows("analytics");
                    with_link_access(request, key.host, Actor::ApiKey(key.id), analytics)
                });
            Ok(authenticated(budget, request, next).await)
        }
        _ => Err(Problem::unauthorized()),
    }
}

fn is_simulation(path: &str) -> bool {
    path.strip_prefix("/api/v1/links/")
        .and_then(|rest| rest.strip_suffix("/policy/simulate"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

fn with_link_access(
    mut request: Request,
    host: Option<String>,
    actor: Actor,
    analytics: bool,
) -> Request {
    request.extensions_mut().insert(LinkAccess {
        host,
        actor,
        analytics,
    });
    request
}

/// Read access to analytics reports for a browser session or a key with the analytics scope.
#[derive(Clone)]
pub(super) struct ReportAccess {
    /// A key's host restriction. Browser sessions and unrestricted keys report on every host.
    pub(super) host: Option<String>,
}

pub(super) async fn report_access(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, Problem> {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return Err(Problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
        ));
    }
    let cookie = session_token(request.headers(), &state.config)?;
    let bearer =
        single_header(request.headers(), header::AUTHORIZATION.as_str())?.map(str::to_owned);
    let (budget, access) = match (cookie, bearer) {
        (Some(token), None) => {
            state.auth.session(&token).await?;
            (
                charge_session(&state, &token),
                Ok(ReportAccess { host: None }),
            )
        }
        (None, Some(value)) => {
            let key = bearer_key(&state, &value).await?;
            let budget = charge(&state, ClientKey::ApiKey(key.id));
            let access = key
                .allows("analytics")
                .then_some(ReportAccess { host: key.host })
                .ok_or(Problem(StatusCode::FORBIDDEN, "insufficient_scope"));
            (budget, access)
        }
        _ => return Err(Problem::unauthorized()),
    };
    let request = access.map(|access| {
        request.extensions_mut().insert(access);
        request
    });
    Ok(authenticated(budget, request, next).await)
}

async fn bearer_key(state: &AppState, value: &str) -> Result<crate::auth::KeyAccess, Problem> {
    let Some((scheme, token)) = value.split_once(' ') else {
        return Err(Problem::unauthorized());
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(Problem::unauthorized());
    }
    let key = state.auth.key(token).await?;
    // A key bound to a host that is no longer configured is marked and stays refused, so
    // configuring the host again later cannot revive a forgotten key.
    if let Some(host) = &key.host
        && !crate::domains::configured(&state.pool, &state.hosts, host)
            .await
            .map_err(|_| Problem::unavailable())?
    {
        state
            .auth
            .retire_keys_of_removed_hosts(&state.hosts, Some(key.id))
            .await?;
        return Err(Problem::unauthorized());
    }
    Ok(key)
}

fn require_origin(headers: &HeaderMap, config: &AdminConfig) -> Result<(), Problem> {
    if single_header(headers, header::ORIGIN.as_str())
        .ok()
        .flatten()
        != Some(config.origin.as_str())
    {
        return Err(Problem(StatusCode::FORBIDDEN, "invalid_origin"));
    }
    Ok(())
}

fn require_form_origin(headers: &HeaderMap, config: &AdminConfig) -> Result<(), Problem> {
    let origin = single_header(headers, header::ORIGIN.as_str())
        .ok()
        .flatten();
    let same_origin =
        single_header(headers, "sec-fetch-site").ok().flatten() == Some("same-origin");
    if origin == Some(config.origin.as_str()) || (same_origin && origin == Some("null")) {
        Ok(())
    } else {
        Err(Problem(StatusCode::FORBIDDEN, "invalid_origin"))
    }
}

fn require_csrf(request: &Request, config: &AdminConfig, csrf: &str) -> Result<(), Problem> {
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        return Ok(());
    }
    require_origin(request.headers(), config)?;
    let valid = single_header(request.headers(), CSRF_HEADER)
        .ok()
        .flatten()
        .is_some_and(|header| bool::from(header.as_bytes().ct_eq(csrf.as_bytes())));
    if !valid {
        return Err(Problem(StatusCode::FORBIDDEN, "invalid_csrf"));
    }
    Ok(())
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, Problem> {
    let values = headers.get_all(name);
    let mut fields = values.iter();
    let first = fields.next();
    if fields.next().is_some() {
        return Err(Problem::unauthorized());
    }
    first
        .map(|value| value.to_str().map_err(|_| Problem::unauthorized()))
        .transpose()
}

pub(super) fn session_token(
    headers: &HeaderMap,
    config: &AdminConfig,
) -> Result<Option<String>, Problem> {
    let mut token = None;
    for field in headers.get_all(header::COOKIE) {
        let value = field.to_str().map_err(|_| Problem::unauthorized())?;
        for item in value.split(';') {
            let Some((name, secret)) = item.trim().split_once('=') else {
                continue;
            };
            if name != config.cookie_name() {
                continue;
            }
            if token.is_some()
                || secret.len() != 64
                || !secret.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(Problem::unauthorized());
            }
            token = Some(secret.to_owned());
        }
    }
    Ok(token)
}

fn rate_error(status: StatusCode) -> Problem {
    if status == StatusCode::TOO_MANY_REQUESTS {
        Problem(status, "try_again_later")
    } else {
        Problem::unavailable()
    }
}
