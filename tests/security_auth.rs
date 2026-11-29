//! Credential lifecycle and detection: audit coverage of refused attempts, link changes, and
//! security notifications that later activity cannot remove. Synthetic data only; nothing here
//! opens a network connection, because no notification job runs and delivery is never tried.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use shortcircuit::{
    AdminConfig, AdminServices, Auth, BootstrapKind, Notifier, Operations, OperationsEnvironment,
    PublicHosts, RuntimeSettings, admin_router_with, open_database,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

const ORIGIN: &str = "https://admin.example";
const HOST: &str = "admin.example";
const PASSWORD: &str = "synthetic-admin-password";
const WEBHOOK: &str = "https://hooks.example/services/synthetic-path";

struct App {
    _temp: tempfile::TempDir,
    admin: Router,
    pool: SqlitePool,
    auth: Auth,
}

struct Session {
    cookie: String,
    csrf: String,
}

impl App {
    async fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("security.db");
        let pool = open_database(&database).await.unwrap();
        let values: HashMap<String, String> = HashMap::new();
        let environment =
            OperationsEnvironment::from_env(move |name| values.get(name).cloned()).unwrap();
        let settings = RuntimeSettings::load(&pool, environment).await.unwrap();
        let admin = admin_router_with(
            pool.clone(),
            PublicHosts::parse("go.example").unwrap(),
            AdminConfig::new(ORIGIN, 8080).unwrap(),
            AdminServices {
                operations: Some(Operations::new(database).with_settings(settings.clone())),
                notifications: Some(Notifier::new(&settings)),
                runtime_settings: Some(settings),
                ..AdminServices::default()
            },
        );
        Self {
            _temp: temp,
            admin,
            auth: Auth::new(pool.clone()),
            pool,
        }
    }

    async fn setup(&self) -> Session {
        let token = self
            .auth
            .issue_bootstrap(BootstrapKind::Setup)
            .await
            .unwrap();
        let response = self
            .anonymous(
                "/api/v1/auth/setup",
                json!({"token": token, "username": "Owner", "password": PASSWORD}),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        session(response).await
    }

    async fn anonymous(&self, path: &str, input: Value) -> Response {
        send(
            &self.admin,
            Method::POST,
            path,
            &[("origin", ORIGIN)],
            Some(input),
            None,
        )
        .await
    }

    async fn call_from(
        &self,
        peer: Option<IpAddr>,
        session: &Session,
        method: Method,
        path: &str,
        input: Option<Value>,
    ) -> Response {
        let headers = [
            ("cookie", session.cookie.as_str()),
            ("origin", ORIGIN),
            ("x-csrf-token", session.csrf.as_str()),
        ];
        send(&self.admin, method, path, &headers, input, peer).await
    }

    async fn call(
        &self,
        session: &Session,
        method: Method,
        path: &str,
        input: Option<Value>,
    ) -> Response {
        self.call_from(None, session, method, path, input).await
    }

    /// Saves a webhook that selects only security events, with the password confirmation.
    async fn configure_security_webhook(&self, session: &Session) {
        let authorize = self
            .call(
                session,
                Method::POST,
                "/api/v1/settings/operations/authorize",
                Some(json!({"password": PASSWORD})),
            )
            .await;
        assert_eq!(authorize.status(), StatusCode::NO_CONTENT);
        let configured = self
            .call(
                session,
                Method::PATCH,
                "/api/v1/settings/operations",
                Some(json!({"notification_webhook_url": WEBHOOK, "notification_events": ["security"]})),
            )
            .await;
        assert_eq!(configured.status(), StatusCode::OK);
    }

    async fn security_rows_for(&self, action: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM notification_outbox
             WHERE event = 'security' AND json_extract(payload, '$.action') = ?",
        )
        .bind(action)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn audit(&self) -> Vec<(String, String, String, Option<i64>, Option<String>)> {
        sqlx::query_as(
            "SELECT action, actor, outcome, object_id, details FROM admin_audit ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn audit_count(&self, action: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM admin_audit WHERE action = ?")
            .bind(action)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    input: Option<Value>,
    peer: Option<IpAddr>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = match input {
        Some(input) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(input.to_string())),
        None => builder.body(Body::empty()),
    }
    .unwrap();
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(peer, 40_000)));
    }
    router.clone().oneshot(request).await.unwrap()
}

async fn body(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

async fn session(response: Response) -> Session {
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = body(response).await["csrf"].as_str().unwrap().to_owned();
    Session { cookie, csrf }
}

fn peer(index: usize) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1 + (index % 5) as u8))
}

#[tokio::test]
async fn security_entries_and_their_notifications_survive_a_flood_of_refused_changes() {
    let app = App::start().await;
    let owner = app.setup().await;
    app.configure_security_webhook(&owner).await;
    // The notification is queued with the audit entry, without waiting for a scan.
    assert_eq!(app.security_rows_for("operations_settings_update").await, 1);

    let key = sqlx::query_scalar::<_, i64>(
        "INSERT INTO admin_api_keys (account_id, token_hash, name, scopes, created_at)
         VALUES (1, randomblob(32), 'control', 1, unixepoch()) RETURNING id",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let revoked = app
        .call(&owner, Method::DELETE, &format!("/api/v1/keys/{key}"), None)
        .await;
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
    assert_eq!(app.security_rows_for("key_revoke").await, 1);

    // Refused changes need no password. Spread over five addresses they stay inside the API
    // budget, but they are aggregated into one entry per minute and cannot push the security
    // entries out of the log.
    let mut refused = 0;
    for index in 0..1001 {
        let response = app
            .call_from(
                Some(peer(index)),
                &owner,
                Method::PATCH,
                "/api/v1/settings/operations",
                Some(json!({"notification_webhook_url": "https://hooks.example/other"})),
            )
            .await;
        if response.status() == StatusCode::FORBIDDEN {
            refused += 1;
        }
    }
    assert_eq!(refused, 1001);
    assert_eq!(app.audit_count("key_revoke").await, 1);
    // One success, and the refused attempts in one entry per minute window.
    let entries = app.audit_count("operations_settings_update").await;
    assert!((2..=3).contains(&entries), "{entries}");
    let counted: i64 = sqlx::query_scalar(
        "SELECT sum(coalesce(json_extract(details, '$.count'), 1)) FROM admin_audit
         WHERE action = 'operations_settings_update' AND outcome = 'rejected'",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(counted, 1001);
    // Each aggregated entry queues one notification, not one per attempt.
    let notified: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_outbox WHERE event = 'security'
         AND json_extract(payload, '$.outcome') = 'rejected'",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!((1..=2).contains(&notified), "{notified}");
}

#[tokio::test]
async fn deselecting_security_events_cannot_withdraw_earlier_notifications() {
    let app = App::start().await;
    let owner = app.setup().await;
    app.configure_security_webhook(&owner).await;
    let key = sqlx::query_scalar::<_, i64>(
        "INSERT INTO admin_api_keys (account_id, token_hash, name, scopes, created_at)
         VALUES (1, randomblob(32), 'control', 1, unixepoch()) RETURNING id",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let revoked = app
        .call(&owner, Method::DELETE, &format!("/api/v1/keys/{key}"), None)
        .await;
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
    // The owner narrows the selection with the password confirmation.
    let authorize = app
        .call(
            &owner,
            Method::POST,
            "/api/v1/settings/operations/authorize",
            Some(json!({"password": PASSWORD})),
        )
        .await;
    assert_eq!(authorize.status(), StatusCode::NO_CONTENT);
    let narrowed = app
        .call(
            &owner,
            Method::PATCH,
            "/api/v1/settings/operations",
            Some(json!({"notification_events": ["backup_failed"]})),
        )
        .await;
    assert_eq!(narrowed.status(), StatusCode::OK);
    // The earlier entry keeps its notification, and the narrowing change is announced too.
    assert_eq!(app.security_rows_for("key_revoke").await, 1);
    assert_eq!(app.security_rows_for("operations_settings_update").await, 2);
    // Later entries no longer queue one.
    let key = sqlx::query_scalar::<_, i64>(
        "INSERT INTO admin_api_keys (account_id, token_hash, name, scopes, created_at)
         VALUES (1, randomblob(32), 'later', 1, unixepoch()) RETURNING id",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    app.call(&owner, Method::DELETE, &format!("/api/v1/keys/{key}"), None)
        .await;
    assert_eq!(app.security_rows_for("key_revoke").await, 1);
}

#[tokio::test]
async fn link_target_changes_and_history_purges_are_audited_without_destinations() {
    let app = App::start().await;
    let owner = app.setup().await;
    let created = app
        .call(
            &owner,
            Method::POST,
            "/api/v1/links",
            Some(json!({"host": "go.example", "slug": "r1", "target": "https://example.org/a"})),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = body(created).await["id"].as_i64().unwrap();
    let title = app
        .call(
            &owner,
            Method::PATCH,
            &format!("/api/v1/links/{id}"),
            Some(json!({"title": "Same destination"})),
        )
        .await;
    assert_eq!(title.status(), StatusCode::OK);
    assert_eq!(app.audit_count("link_target_change").await, 0);
    let edited = app
        .call(
            &owner,
            Method::PATCH,
            &format!("/api/v1/links/{id}"),
            Some(json!({"target": "https://example.org/changed"})),
        )
        .await;
    assert_eq!(edited.status(), StatusCode::OK);
    let purge = app
        .call(
            &owner,
            Method::DELETE,
            &format!("/api/v1/links/{id}/history"),
            None,
        )
        .await;
    assert_eq!(purge.status(), StatusCode::NO_CONTENT);
    let entries: Vec<_> = app
        .audit()
        .await
        .into_iter()
        .filter(|entry| entry.0.starts_with("link_"))
        .collect();
    assert_eq!(
        entries,
        [
            (
                "link_target_change".to_owned(),
                "admin".to_owned(),
                "success".to_owned(),
                Some(id),
                None
            ),
            (
                "link_history_purge".to_owned(),
                "admin".to_owned(),
                "success".to_owned(),
                Some(id),
                None
            ),
        ]
    );
    let text = body(app.call(&owner, Method::GET, "/api/v1/audit", None).await)
        .await
        .to_string();
    assert!(!text.contains("example.org"), "{text}");
}

#[tokio::test]
async fn refused_sign_in_setup_and_recovery_attempts_are_audited_in_aggregate() {
    let app = App::start().await;
    app.setup().await;
    let before = app.audit().await.len();
    for _ in 0..3 {
        let response = app
            .anonymous(
                "/api/v1/auth/login",
                json!({"username": "Owner", "password": "wrong-password-123"}),
            )
            .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let unknown = app
        .anonymous(
            "/api/v1/auth/login",
            json!({"username": "nobody", "password": "wrong-password-123"}),
        )
        .await;
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
    for (path, input) in [
        (
            "/api/v1/auth/setup",
            json!({"token": "0".repeat(64), "username": "x", "password": PASSWORD}),
        ),
        (
            "/api/v1/auth/recover",
            json!({"token": "0".repeat(64), "password": PASSWORD}),
        ),
    ] {
        let response = app.anonymous(path, input).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    let added: Vec<_> = app.audit().await.split_off(before);
    let mut login_attempts = 0;
    for (action, actor, outcome, object, details) in &added {
        assert_eq!(
            (actor.as_str(), outcome.as_str(), *object),
            ("anonymous", "rejected", None)
        );
        // Neither the username nor any address is recorded.
        let details = details.as_deref().unwrap_or("{}");
        assert!(
            !details.contains("Owner") && !details.contains("nobody"),
            "{details}"
        );
        if action == "login" {
            let count: Value = serde_json::from_str(details).unwrap();
            login_attempts += count["count"].as_i64().unwrap_or(1);
        }
    }
    let actions: Vec<&str> = added.iter().map(|entry| entry.0.as_str()).collect();
    assert!(actions.contains(&"account_setup") && actions.contains(&"account_recovery"));
    // Four refused sign-ins, in one entry unless a minute boundary passed in between.
    assert!(
        (1..=2).contains(&actions.iter().filter(|action| **action == "login").count()),
        "{actions:?}"
    );
    assert_eq!(login_attempts, 4);
}

#[tokio::test]
async fn a_session_without_the_password_cannot_silence_security_notifications() {
    let app = App::start().await;
    let owner = app.setup().await;
    app.configure_security_webhook(&owner).await;
    for input in [
        json!({"notification_events": ["backup_failed"]}),
        json!({"notification_events": ["backup_failed"], "notification_click_milestones": [10]}),
        json!({"notification_webhook_url": ""}),
        json!({"reset": ["notification_webhook_url"]}),
    ] {
        let response = app
            .call(
                &owner,
                Method::PATCH,
                "/api/v1/settings/operations",
                Some(input.clone()),
            )
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{input}");
        assert_eq!(
            body(response).await["code"],
            "operation_authorization_required"
        );
    }
    let settings = body(
        app.call(&owner, Method::GET, "/api/v1/settings/operations", None)
            .await,
    )
    .await;
    assert_eq!(
        settings["notification_events"]["value"],
        json!(["security"])
    );
    assert_eq!(settings["notifications_active"], true);
    // The refused attempts are reported, aggregated per minute.
    let refused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_outbox WHERE event = 'security'
         AND json_extract(payload, '$.action') = 'operations_settings_update'
         AND json_extract(payload, '$.outcome') = 'rejected'",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!((1..=2).contains(&refused), "{refused}");
}
