mod access;
pub(crate) mod admin_security;
mod assets;
mod body_deadline;
mod bulk;
mod catalog;
mod catalog_search;
mod destination_policy;
mod duplicates;
mod exchange;
mod links;
mod metrics;
mod monitoring;
mod notification_routes;
mod operation_settings;
mod operations;
mod overview;
mod public_pages;
mod qr_templates;
mod titles;

use std::{path::PathBuf, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::{
    admin::admin_security::{AuditAction, AuditActor, AuditOutcome, audit_event},
    analytics::Analytics,
    auth::{Auth, AuthError, BootstrapKind, IssuedSession, KeyMeta, Session},
    http::response_headers,
    input::{PublicHosts, normalize_host},
    monitor::Monitor,
    notifications::Notifier,
    rate_limit::{AttemptLimiter, Reserve},
    runtime_settings::RuntimeSettings,
    titles::TitleLookup,
};

pub use access::AdminConfig;
pub use operations::Operations;

const BODY_LIMIT: usize = 32_768;

#[derive(Clone)]
struct AppState {
    pool: SqlitePool,
    auth: Auth,
    hosts: PublicHosts,
    config: Arc<AdminConfig>,
    /// Sign-in attempts: only failed ones fill the shared ceiling.
    attempts: Arc<AttemptLimiter>,
    /// Setup and recovery with a CLI token: a budget per client key only.
    bootstrap_attempts: Arc<AttemptLimiter>,
    sensitive_attempts: Arc<AttemptLimiter>,
    /// Admin API requests without valid credentials, per client key and process.
    api_attempts: Arc<AttemptLimiter>,
    /// Authenticated admin API requests, per session or API key and process.
    api_credentials: Arc<AttemptLimiter>,
    /// The live database, when browser restores are available, to discard a staged restore
    /// when the credentials are reset.
    database: Option<PathBuf>,
    /// Notifications for events the admin listener observes, such as sign-ins.
    notifications: Option<Notifier>,
}

/// Optional services that add routes to the admin listener.
#[derive(Default)]
pub struct AdminServices {
    pub analytics: Option<Analytics>,
    pub operations: Option<Operations>,
    pub monitor: Option<Monitor>,
    pub titles: Option<TitleLookup>,
    pub notifications: Option<Notifier>,
    /// Settings > Operations. Its routes also need `operations` for password confirmation.
    pub runtime_settings: Option<RuntimeSettings>,
}

pub fn admin_router(pool: SqlitePool, hosts: PublicHosts, config: AdminConfig) -> Router {
    admin_router_with(pool, hosts, config, AdminServices::default())
}

pub fn admin_router_with_analytics(
    pool: SqlitePool,
    hosts: PublicHosts,
    config: AdminConfig,
    analytics: Analytics,
) -> Router {
    admin_router_with(
        pool,
        hosts,
        config,
        AdminServices {
            analytics: Some(analytics),
            ..AdminServices::default()
        },
    )
}

pub fn admin_router_with(
    pool: SqlitePool,
    hosts: PublicHosts,
    config: AdminConfig,
    services: AdminServices,
) -> Router {
    let AdminServices {
        analytics,
        operations,
        monitor,
        titles,
        notifications,
        runtime_settings,
    } = services;
    let state = AppState {
        pool: pool.clone(),
        auth: Auth::new(pool.clone()),
        hosts,
        attempts: Arc::new(
            AttemptLimiter::with_limit("sign_in", config.entry_limit)
                .with_reserve(Reserve::VERIFICATION),
        ),
        bootstrap_attempts: Arc::new(
            AttemptLimiter::with_limit("setup_and_recovery", config.bootstrap_limit())
                .with_reserve(Reserve::VERIFICATION),
        ),
        sensitive_attempts: Arc::new(AttemptLimiter::with_limit(
            "password_confirmation",
            config.sensitive_limit,
        )),
        api_attempts: Arc::new(
            AttemptLimiter::with_limit("api_unauthenticated", config.api_limit)
                .with_reserve(Reserve::REQUESTS),
        ),
        api_credentials: Arc::new(AttemptLimiter::with_limit(
            "api_authenticated",
            config.api_limit,
        )),
        config: Arc::new(config),
        database: operations.as_ref().map(Operations::database),
        notifications: notifications.clone(),
    };

    let settings_routes = match (&operations, runtime_settings) {
        (Some(operations), Some(settings)) => {
            operation_settings::routes(operations.clone(), settings)
        }
        _ => Router::new(),
    };
    let sign_in = Router::new()
        .route("/api/v1/auth/setup", post(setup))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/recover", post(recover))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            access::entry_access,
        ));
    let session_routes = Router::new()
        .route("/api/v1/openapi.json", get(openapi))
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/password", post(change_password))
        .route("/api/v1/keys", get(list_keys).post(create_key))
        .route("/api/v1/keys/{id}", delete(revoke_key))
        .route("/api/v1/keys/{id}/rotate", post(admin_security::rotate_key))
        .route("/api/v1/audit", get(admin_security::list_audit))
        .merge(overview::routes(monitor.clone()))
        .merge(operations.map_or_else(Router::new, |operations| {
            operations::routes(operations, analytics.as_ref().map(Analytics::health))
        }))
        .merge(settings_routes)
        .merge(monitor.map_or_else(Router::new, monitoring::routes))
        .merge(qr_templates::routes())
        .merge(links::qr_logo_routes())
        .merge(catalog_search::routes())
        .merge(bulk::routes())
        .merge(destination_policy::routes())
        .merge(public_pages::routes())
        .merge(titles.map_or_else(Router::new, titles::routes))
        .merge(notification_routes::routes(notifications))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            access::browser_access,
        ));
    let link_routes = links::routes(pool.clone(), state.clone()).route_layer(
        middleware::from_fn_with_state(state.clone(), access::link_access),
    );
    let catalog_routes =
        catalog::routes(pool.clone(), state.hosts.clone(), state.config.local_port).route_layer(
            middleware::from_fn_with_state(state.clone(), access::browser_access),
        );
    let analytics_routes = analytics.map_or_else(Router::new, |service| {
        metrics::report_routes(pool.clone(), service.clone())
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                access::report_access,
            ))
            .merge(
                metrics::management_routes(pool.clone(), service).route_layer(
                    middleware::from_fn_with_state(state.clone(), access::browser_access),
                ),
            )
    });
    let exchange_routes = exchange::routes(pool.clone(), state.hosts.clone()).route_layer(
        middleware::from_fn_with_state(state.clone(), access::browser_access),
    );
    let duplicate_routes =
        duplicates::routes(pool.clone(), state.hosts.clone(), state.config.local_port).route_layer(
            middleware::from_fn_with_state(state.clone(), access::browser_access),
        );
    let application = Router::new()
        .route("/api/v1/auth/session", get(session_status))
        .merge(sign_in)
        .merge(session_routes)
        .with_state(state.clone())
        .merge(link_routes)
        .merge(catalog_routes)
        .merge(analytics_routes)
        .merge(exchange_routes)
        .merge(duplicate_routes)
        .merge(assets::routes())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            access::api_limit,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            access::admin_host,
        ));

    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(move || readiness(pool)))
        .merge(application)
        .fallback(move |request: axum::extract::Request| access::unrouted(state.clone(), request))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn(|request, next| {
            body_deadline::limit_body_time(request, next, body_deadline::BODY_DEADLINE)
        }))
        .layer(middleware::from_fn(assets::security_headers))
        .layer(middleware::from_fn(response_headers))
}

async fn openapi() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/json")],
        include_str!("../docs/openapi.json"),
    )
}

async fn readiness(pool: SqlitePool) -> StatusCode {
    match sqlx::query_scalar::<_, i64>("SELECT 1 FROM links LIMIT 1")
        .fetch_optional(&pool)
        .await
    {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Serialize)]
struct SessionStatus {
    setup_required: bool,
    user: Option<Session>,
}

async fn session_status(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Response, Problem> {
    let setup_required = !state.auth.has_account().await?;
    let mut charged = None;
    let user = if let Some(token) = access::session_token(&headers, &state.config)? {
        match state.auth.session(&token).await {
            Ok(session) => {
                match access::charge_session(&state, &token) {
                    Ok(marker) => charged = Some(marker),
                    Err(problem) => return Ok(access::charged(problem.into_response())),
                }
                Some(session)
            }
            Err(AuthError::Unauthorized) => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let mut response = Json(SessionStatus {
        setup_required,
        user,
    })
    .into_response();
    if let Some(charged) = charged {
        response.extensions_mut().insert(charged);
    }
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    username: String,
    password: String,
    token: String,
}

async fn setup(
    State(state): State<AppState>,
    body: Result<Json<Setup>, JsonRejection>,
) -> Result<Response, Problem> {
    let input = json_payload(body)?;
    // Only a valid token sets a staged restore aside, so refused attempts never touch it.
    let held = if state
        .auth
        .bootstrap_valid(BootstrapKind::Setup, &input.token)
        .await
    {
        hold_staged_restore(&state).await
    } else {
        None
    };
    let result = state
        .auth
        .setup_with(
            &input.token,
            &input.username,
            &input.password,
            held.is_some(),
        )
        .await;
    let result = finish_reset(&state, held, result, "account_setup").await;
    let issued = refused_attempt(&state, AuditAction::AccountSetup, result).await?;
    Ok(session_response(&state.config, issued, StatusCode::CREATED))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: String,
}

async fn login(
    State(state): State<AppState>,
    body: Result<Json<Login>, JsonRejection>,
) -> Result<Response, Problem> {
    let input = json_payload(body)?;
    let issued = refused_attempt(
        &state,
        AuditAction::Login,
        state.auth.login(&input.username, &input.password).await,
    )
    .await?;
    Ok(session_response(&state.config, issued, StatusCode::OK))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    token: String,
    password: String,
}

async fn recover(
    State(state): State<AppState>,
    body: Result<Json<Recovery>, JsonRejection>,
) -> Result<Response, Problem> {
    let input = json_payload(body)?;
    let held = if state
        .auth
        .bootstrap_valid(BootstrapKind::Recovery, &input.token)
        .await
    {
        hold_staged_restore(&state).await
    } else {
        None
    };
    let result = state
        .auth
        .recover_with(&input.token, &input.password, held.is_some())
        .await;
    let result = finish_reset(&state, held, result, "account_recovery").await;
    let issued = refused_attempt(&state, AuditAction::AccountRecovery, result).await?;
    Ok(session_response(&state.config, issued, StatusCode::OK))
}

/// Records a refused sign-in, setup, or recovery attempt without the username or the client
/// address. The schema aggregates repeated attempts into one entry per action and minute.
async fn refused_attempt<T>(
    state: &AppState,
    action: AuditAction,
    result: Result<T, AuthError>,
) -> Result<T, AuthError> {
    if matches!(result, Err(AuthError::Unauthorized))
        && audit_event(
            &state.pool,
            action,
            AuditActor::Anonymous,
            None,
            AuditOutcome::Rejected,
        )
        .await
        .is_err()
    {
        tracing::warn!("could not record a refused sign-in attempt");
    }
    result
}

async fn logout(
    State(state): State<AppState>,
    Extension(token): Extension<access::BrowserToken>,
) -> Result<Response, Problem> {
    state.auth.logout(&token.0).await?;
    // Cached responses, such as preview images, do not outlive the session in this browser.
    Ok((
        StatusCode::NO_CONTENT,
        [
            (header::SET_COOKIE, state.config.cookie("", 0)),
            (
                header::HeaderName::from_static("clear-site-data"),
                HeaderValue::from_static("\"cache\""),
            ),
        ],
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordChange {
    current_password: String,
    password: String,
    /// Keeps the API keys. By default a password change revokes them.
    #[serde(default)]
    keep_keys: bool,
}

async fn change_password(
    State(state): State<AppState>,
    Extension(token): Extension<access::BrowserToken>,
    body: Result<Json<PasswordChange>, JsonRejection>,
) -> Result<Response, Problem> {
    let input = json_payload(body)?;
    let held = hold_staged_restore(&state).await;
    let result = state
        .auth
        .change_password_with(
            &token.0,
            &input.current_password,
            &input.password,
            input.keep_keys,
            held.is_some(),
        )
        .await;
    // A wrong current password is audited like the other password confirmations.
    if matches!(result, Err(AuthError::IncorrectPassword))
        && audit_event(
            &state.pool,
            AuditAction::PasswordChange,
            AuditActor::Admin,
            None,
            AuditOutcome::Rejected,
        )
        .await
        .is_err()
    {
        tracing::warn!("could not record a refused password change");
    }
    let updated = finish_reset(&state, held, result, "password_change").await?;
    Ok(session_response(&state.config, updated, StatusCode::OK))
}

/// Sets a staged browser restore aside before a credential reset commits, so that no crash can
/// later activate it with the earlier credentials. A held restore is never applied, and the
/// next start removes it.
async fn hold_staged_restore(state: &AppState) -> Option<crate::restore::HeldRestore> {
    let database = state.database.clone()?;
    match tokio::task::spawn_blocking(move || crate::restore::hold_pending_restore(&database)).await
    {
        Ok(Ok(held)) => held,
        _ => {
            tracing::warn!("could not set the staged browser restore aside");
            None
        }
    }
}

/// Discards a held restore after a successful reset, whose transaction recorded the discard, or
/// stages it again after a failed one. A restore staged while the reset ran is discarded too.
async fn finish_reset<T>(
    state: &AppState,
    held: Option<crate::restore::HeldRestore>,
    result: Result<T, AuthError>,
    reason: &'static str,
) -> Result<T, AuthError> {
    if let Some(held) = held {
        let succeeded = result.is_ok();
        let finished = tokio::task::spawn_blocking(move || {
            if succeeded {
                held.discard()
            } else {
                held.restage()
            }
        })
        .await;
        if !matches!(finished, Ok(Ok(()))) {
            tracing::warn!("could not finish the set-aside browser restore");
        }
    }
    if result.is_ok() {
        discard_staged_restore(state, reason).await;
    }
    result
}

/// Discards a browser restore that was staged while the credentials were reset, so it cannot
/// bring back earlier credentials at the next restart. The discard is audited as a
/// `restore_cancel` entry with the reason. The upload route checks the session again after
/// staging, which covers an upload that finishes after this point.
async fn discard_staged_restore(state: &AppState, reason: &'static str) {
    let Some(database) = state.database.clone() else {
        return;
    };
    let result =
        tokio::task::spawn_blocking(move || crate::restore::cancel_pending_restore(&database))
            .await;
    let outcome = match result {
        Ok(Ok(())) => AuditOutcome::Success,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return,
        _ => {
            tracing::warn!("could not discard the staged browser restore");
            AuditOutcome::Failed
        }
    };
    let mut connection = match state.pool.acquire().await {
        Ok(connection) => connection,
        Err(_) => {
            tracing::warn!("could not record the discarded browser restore");
            return;
        }
    };
    if admin_security::record_audit_details(
        &mut connection,
        AuditAction::RestoreCancel,
        AuditActor::Admin,
        None,
        outcome,
        Some(&serde_json::json!({ "reason": reason })),
    )
    .await
    .is_err()
    {
        tracing::warn!("could not record the discarded browser restore");
    }
}

fn session_response(config: &AdminConfig, input: IssuedSession, status: StatusCode) -> Response {
    let cookie = config.cookie(&input.token, 43_200);
    (status, [(header::SET_COOKIE, cookie)], Json(input.session)).into_response()
}

#[derive(Serialize)]
struct KeyList {
    items: Vec<KeyMeta>,
}

async fn list_keys(State(state): State<AppState>) -> Result<Json<KeyList>, Problem> {
    state
        .auth
        .retire_keys_of_removed_hosts(&state.hosts, None)
        .await?;
    let removed = state.auth.keys_of_removed_hosts().await?;
    let mut items = state.auth.list_keys().await?;
    for key in &mut items {
        key.host_unavailable = removed.contains(&key.id);
    }
    Ok(Json(KeyList { items }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyInput {
    /// The administrator password, verified like a key rotation.
    current_password: String,
    name: String,
    scopes: Vec<String>,
    host: Option<String>,
    /// At most `KEY_MAX_LIFETIME_SECONDS` ahead. Without it the key expires after 90 days.
    expires_at: Option<i64>,
}

#[derive(Serialize)]
struct KeyCreated {
    key: KeyMeta,
    token: String,
}

async fn create_key(
    State(state): State<AppState>,
    Extension(token): Extension<access::BrowserToken>,
    body: Result<Json<KeyInput>, JsonRejection>,
) -> Result<(StatusCode, Json<KeyCreated>), Problem> {
    let input = json_payload(body)?;
    // The host must be configured when the key is written; the insert transaction checks it.
    let host = input
        .host
        .map(|raw| normalize_host(&raw).ok_or_else(|| Problem::invalid("invalid_host")))
        .transpose()?;
    let issued = match state
        .auth
        .create_key_for_session(
            &token.0,
            &input.current_password,
            &input.name,
            input.scopes,
            host,
            input.expires_at,
            &state.hosts,
        )
        .await
    {
        Ok(issued) => issued,
        Err(AuthError::IncorrectPassword) => {
            if audit_event(
                &state.pool,
                AuditAction::KeyCreate,
                AuditActor::Admin,
                None,
                AuditOutcome::Rejected,
            )
            .await
            .is_err()
            {
                tracing::warn!("could not record a refused key creation");
            }
            return Err(AuthError::IncorrectPassword.into());
        }
        Err(error) => return Err(error.into()),
    };
    Ok((
        StatusCode::CREATED,
        Json(KeyCreated {
            key: issued.key,
            token: issued.token,
        }),
    ))
}

async fn revoke_key(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
) -> Result<StatusCode, Problem> {
    state.auth.revoke_key(resource_id(id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn json_payload<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, Problem> {
    value
        .map(|Json(body)| body)
        .map_err(|error| Problem(error.status(), "invalid_request"))
}

fn resource_id(value: Result<Path<i64>, PathRejection>) -> Result<i64, Problem> {
    value
        .ok()
        .map(|Path(id)| id)
        .filter(|id| *id > 0)
        .ok_or(Problem(StatusCode::NOT_FOUND, "not_found"))
}

#[derive(Serialize)]
struct ErrorBody {
    status: u16,
    title: &'static str,
    code: &'static str,
    /// The 1-based item or data row that failed, for multi-row requests such as imports.
    #[serde(skip_serializing_if = "Option::is_none")]
    row: Option<usize>,
    /// The exchange field that failed in `row`, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'static str>,
}

struct Problem(StatusCode, &'static str);

impl Problem {
    fn invalid(code: &'static str) -> Self {
        Self(StatusCode::UNPROCESSABLE_ENTITY, code)
    }

    fn unavailable() -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
    }

    fn unauthorized() -> Self {
        Self(StatusCode::UNAUTHORIZED, "authentication_required")
    }
}

impl From<AuthError> for Problem {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Invalid => Self::invalid("invalid_auth_input"),
            AuthError::InvalidExpiry => Self::invalid("invalid_expiration"),
            AuthError::InvalidHost => Self::invalid("invalid_host"),
            AuthError::Unauthorized => Self::unauthorized(),
            AuthError::IncorrectPassword => Self(StatusCode::FORBIDDEN, "invalid_current_password"),
            AuthError::PasswordUnchanged => Self::invalid("password_unchanged"),
            AuthError::NotFound => Self(StatusCode::NOT_FOUND, "not_found"),
            AuthError::Conflict => Self(StatusCode::CONFLICT, "auth_conflict"),
            AuthError::Busy => Self(StatusCode::TOO_MANY_REQUESTS, "try_again_later"),
            AuthError::Unavailable => Self::unavailable(),
        }
    }
}

/// A problem located at one row of a multi-row request. It adds `row` and, when known, `field`
/// to the problem document and never echoes submitted values.
struct RowProblem {
    problem: Problem,
    row: Option<usize>,
    field: Option<&'static str>,
}

impl RowProblem {
    fn at(problem: Problem, row: usize, field: Option<&'static str>) -> Self {
        Self {
            problem,
            row: Some(row),
            field,
        }
    }
}

impl From<Problem> for RowProblem {
    fn from(problem: Problem) -> Self {
        Self {
            problem,
            row: None,
            field: None,
        }
    }
}

impl IntoResponse for RowProblem {
    fn into_response(self) -> Response {
        self.problem.respond(self.row, self.field)
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        self.respond(None, None)
    }
}

impl Problem {
    fn respond(self, row: Option<usize>, field: Option<&'static str>) -> Response {
        let mut response = (
            self.0,
            Json(ErrorBody {
                status: self.0.as_u16(),
                title: self.0.canonical_reason().unwrap_or("Request failed"),
                code: self.1,
                row,
                field: row.and(field),
            }),
        )
            .into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if self.0 == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if self.0 == StatusCode::TOO_MANY_REQUESTS {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        }
        response
    }
}
