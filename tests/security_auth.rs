//! Credential lifecycle and detection: the password for key creation, key lifetimes, credential
//! resets that revoke keys and staged restores, audit coverage of refused attempts and link
//! changes, and security notifications that later activity cannot remove. Synthetic data only; nothing here
//! opens a network connection, because no notification job runs and delivery is never tried.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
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
    PublicHosts, RuntimeSettings, admin_router_with, apply_pending_restore, open_database,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

const ORIGIN: &str = "https://admin.example";
const HOST: &str = "admin.example";
const PASSWORD: &str = "synthetic-admin-password";
const NEW_PASSWORD: &str = "synthetic-admin-password-2";
const RECOVERED_PASSWORD: &str = "synthetic-admin-password-3";
const DAY: i64 = 86_400;
const WEBHOOK: &str = "https://hooks.example/services/synthetic-path";

struct App {
    _temp: tempfile::TempDir,
    database: PathBuf,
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
                operations: Some(Operations::new(database.clone()).with_settings(settings.clone())),
                notifications: Some(Notifier::new(&settings)),
                runtime_settings: Some(settings),
                ..AdminServices::default()
            },
        );
        Self {
            _temp: temp,
            database,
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

    async fn create_key(&self, session: &Session, input: Value) -> Response {
        self.call(session, Method::POST, "/api/v1/keys", Some(input))
            .await
    }

    async fn bearer(&self, token: &str) -> StatusCode {
        send(
            &self.admin,
            Method::GET,
            "/api/v1/links",
            &[("authorization", &format!("Bearer {token}"))],
            None,
            None,
        )
        .await
        .status()
    }

    async fn now(&self) -> i64 {
        sqlx::query_scalar("SELECT unixepoch()")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn change_password(&self, session: &Session, input: Value) -> Response {
        self.call(session, Method::POST, "/api/v1/auth/password", Some(input))
            .await
    }

    async fn recover(&self) -> Response {
        let token = self
            .auth
            .issue_bootstrap(BootstrapKind::Recovery)
            .await
            .unwrap();
        self.anonymous(
            "/api/v1/auth/recover",
            json!({"token": token, "password": RECOVERED_PASSWORD}),
        )
        .await
    }

    /// Downloads a snapshot and stages it as a browser restore, both with the password.
    async fn stage_restore(&self, session: &Session) {
        for path in [
            "/api/v1/system/backup/authorize",
            "/api/v1/system/restore/authorize",
        ] {
            let response = self
                .call(
                    session,
                    Method::POST,
                    path,
                    Some(json!({"password": PASSWORD})),
                )
                .await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{path}");
        }
        let snapshot = self
            .call(session, Method::GET, "/api/v1/system/backup", None)
            .await;
        assert_eq!(snapshot.status(), StatusCode::OK);
        let bytes = to_bytes(snapshot.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/system/restore")
            .header(header::HOST, HOST)
            .header("origin", ORIGIN)
            .header("cookie", &session.cookie)
            .header("x-csrf-token", &session.csrf)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(bytes))
            .unwrap();
        let staged = self.admin.clone().oneshot(request).await.unwrap();
        assert_eq!(staged.status(), StatusCode::CREATED);
        assert_eq!(self.restore_status(session).await, "pending_restart");
    }

    async fn restore_status(&self, session: &Session) -> String {
        let system = body(
            self.call(session, Method::GET, "/api/v1/system", None)
                .await,
        )
        .await;
        system["restore_status"].as_str().unwrap().to_owned()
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

    // Refused changes need no password. Authenticated requests are charged to the session's
    // API budget, so spreading them over several addresses does not help; whatever gets through
    // is aggregated into one entry per minute and cannot push the security entries out of the log.
    let mut refused = 0;
    let mut limited = 0;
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
        match response.status() {
            StatusCode::FORBIDDEN => refused += 1,
            StatusCode::TOO_MANY_REQUESTS => limited += 1,
            status => panic!("unexpected {status}"),
        }
    }
    assert_eq!(refused + limited, 1001);
    assert!(
        refused > 0 && limited > 0,
        "{refused} refused, {limited} limited"
    );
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
    assert_eq!(counted, i64::from(refused));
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
    // A pending recovery token, so a wrong one is checked and audited.
    app.auth
        .issue_bootstrap(BootstrapKind::Recovery)
        .await
        .unwrap();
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
    // Without a pending token of its kind, a setup or recovery attempt is refused before any
    // token check and is not audited. With one pending, a wrong token is audited.
    let response = app
        .anonymous(
            "/api/v1/auth/setup",
            json!({"token": "0".repeat(64), "username": "x", "password": PASSWORD}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .anonymous(
            "/api/v1/auth/recover",
            json!({"token": "0".repeat(64), "password": PASSWORD}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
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
    assert!(!actions.contains(&"account_setup") && actions.contains(&"account_recovery"));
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

#[tokio::test]
async fn creating_a_key_needs_the_current_password() {
    let app = App::start().await;
    let owner = app.setup().await;
    // A browser session alone (cookie, Origin, CSRF) can no longer mint a key.
    let missing = app
        .create_key(
            &owner,
            json!({"name": "thief", "scopes": ["read", "write", "delete"]}),
        )
        .await;
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let wrong = app
        .create_key(
            &owner,
            json!({"current_password": "not-the-password", "name": "thief", "scopes": ["read"]}),
        )
        .await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    assert_eq!(body(wrong).await["code"], "invalid_current_password");
    let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_api_keys")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(keys, 0);
    assert!(
        app.audit()
            .await
            .iter()
            .any(|entry| entry.0 == "key_create" && entry.2 == "rejected")
    );
    // The session stays usable after a mistyped password.
    let listed = app.call(&owner, Method::GET, "/api/v1/keys", None).await;
    assert_eq!(listed.status(), StatusCode::OK);

    let created = app
        .create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "automation", "scopes": ["read"]}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body(created).await;
    assert_eq!(
        app.bearer(created["token"].as_str().unwrap()).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn new_and_rotated_keys_have_a_bounded_lifetime_and_older_keys_keep_working() {
    let app = App::start().await;
    let owner = app.setup().await;
    let now = app.now().await;
    // Without an expiry, a key expires after 90 days, counted from the moment of the request.
    let before = app.now().await;
    let default = body(
        app.create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "default", "scopes": ["read"]}),
        )
        .await,
    )
    .await;
    let after = app.now().await;
    let expires = default["key"]["expires_at"].as_i64().unwrap();
    assert!(
        (before + 90 * DAY..=after + 90 * DAY).contains(&expires),
        "{expires}"
    );
    for (expires_at, status) in [
        (now + 367 * DAY, StatusCode::UNPROCESSABLE_ENTITY),
        (99_999_999_999_999, StatusCode::UNPROCESSABLE_ENTITY),
        (now - 1, StatusCode::UNPROCESSABLE_ENTITY),
        (now + 365 * DAY, StatusCode::CREATED),
    ] {
        let response = app
            .create_key(
                &owner,
                json!({"current_password": PASSWORD, "name": "bounded", "scopes": ["read"], "expires_at": expires_at}),
            )
            .await;
        assert_eq!(response.status(), status, "{expires_at}");
        if status != StatusCode::CREATED {
            assert_eq!(body(response).await["code"], "invalid_expiration");
        }
    }

    // A key from before the limit, without an expiry, keeps working after the upgrade.
    let legacy = app
        .auth
        .create_key("legacy", vec!["read".into()], None, None)
        .await
        .unwrap();
    sqlx::query("UPDATE admin_api_keys SET expires_at = NULL WHERE id = ?")
        .bind(legacy.key.id)
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(app.bearer(&legacy.token).await, StatusCode::OK);
    let listed = body(app.call(&owner, Method::GET, "/api/v1/keys", None).await).await;
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key["id"] == legacy.key.id && key["expires_at"].is_null())
    );
    // Rotating it gives the replacement the maximum lifetime.
    let before = app.now().await;
    let rotated = app
        .call(
            &owner,
            Method::POST,
            &format!("/api/v1/keys/{}/rotate", legacy.key.id),
            Some(json!({"current_password": PASSWORD})),
        )
        .await;
    assert_eq!(rotated.status(), StatusCode::CREATED);
    let after = app.now().await;
    let rotated = body(rotated).await;
    let expires = rotated["key"]["expires_at"].as_i64().unwrap();
    assert!(
        (before + 366 * DAY..=after + 366 * DAY).contains(&expires),
        "{expires}"
    );
}

#[tokio::test]
async fn a_password_change_revokes_keys_unless_kept_and_recovery_always_revokes_them() {
    let app = App::start().await;
    let owner = app.setup().await;
    let key = |name: &'static str| json!({"current_password": PASSWORD, "name": name, "scopes": ["read", "write", "delete", "analytics"]});
    let first = body(app.create_key(&owner, key("first")).await).await;
    let first = first["token"].as_str().unwrap().to_owned();
    assert_eq!(app.bearer(&first).await, StatusCode::OK);

    // By default, a password change revokes every key.
    let changed = app
        .change_password(
            &owner,
            json!({"current_password": PASSWORD, "password": NEW_PASSWORD}),
        )
        .await;
    assert_eq!(changed.status(), StatusCode::OK);
    let owner = session(changed).await;
    assert_eq!(app.bearer(&first).await, StatusCode::UNAUTHORIZED);
    let revocations: Vec<_> = app
        .audit()
        .await
        .into_iter()
        .filter(|entry| entry.0 == "key_revoke")
        .collect();
    assert_eq!(revocations.len(), 1);
    assert_eq!(
        revocations[0].4.as_deref(),
        Some(r#"{"reason":"password_change"}"#)
    );

    // `keep_keys` keeps them.
    let second = body(
        app.create_key(
            &owner,
            json!({"current_password": NEW_PASSWORD, "name": "second", "scopes": ["read"]}),
        )
        .await,
    )
    .await;
    let second = second["token"].as_str().unwrap().to_owned();
    let kept = app
        .change_password(
            &owner,
            json!({"current_password": NEW_PASSWORD, "password": PASSWORD, "keep_keys": true}),
        )
        .await;
    assert_eq!(kept.status(), StatusCode::OK);
    assert_eq!(app.bearer(&second).await, StatusCode::OK);
    let owner = session(kept).await;

    // CLI recovery revokes every key and every session.
    let recovered = app.recover().await;
    assert_eq!(recovered.status(), StatusCode::OK);
    assert_eq!(app.bearer(&second).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        app.call(&owner, Method::GET, "/api/v1/keys", None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let reasons: Vec<Option<String>> = app
        .audit()
        .await
        .into_iter()
        .filter(|entry| entry.0 == "key_revoke")
        .map(|entry| entry.4)
        .collect();
    assert_eq!(
        reasons.last().cloned().flatten().as_deref(),
        Some(r#"{"reason":"account_recovery"}"#)
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_api_keys")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_restore_staged_before_a_credential_reset_never_activates() {
    for reset in ["password", "recovery"] {
        let app = App::start().await;
        let owner = app.setup().await;
        app.stage_restore(&owner).await;
        let response = match reset {
            "password" => {
                app.change_password(
                    &owner,
                    json!({"current_password": PASSWORD, "password": NEW_PASSWORD, "keep_keys": true}),
                )
                .await
            }
            _ => app.recover().await,
        };
        assert_eq!(response.status(), StatusCode::OK, "{reset}");
        let current = session(response).await;
        assert_eq!(app.restore_status(&current).await, "none", "{reset}");
        let discarded: Vec<_> = app
            .audit()
            .await
            .into_iter()
            .filter(|entry| entry.0 == "restore_cancel")
            .collect();
        let reason = if reset == "password" {
            "password_change"
        } else {
            "account_recovery"
        };
        assert_eq!(discarded.len(), 1, "{reset}");
        assert_eq!(discarded[0].2, "success");
        assert_eq!(
            discarded[0].4.as_deref(),
            Some(format!(r#"{{"reason":"{reason}"}}"#).as_str())
        );
        // The next start has nothing to activate, so the new password stays valid.
        app.pool.close().await;
        let (_lock, applied) = apply_pending_restore(&app.database).await.unwrap();
        assert_eq!(applied, None, "{reset}");
        let pool = open_database(&app.database).await.unwrap();
        let password = if reset == "password" {
            NEW_PASSWORD
        } else {
            RECOVERED_PASSWORD
        };
        assert!(
            Auth::new(pool).login("Owner", password).await.is_ok(),
            "{reset}"
        );
    }
}

#[tokio::test]
async fn destination_changes_and_sign_ins_outlive_a_flood_and_bulk_edits_stay_bounded() {
    let app = App::start().await;
    let owner = app.setup().await;
    let created = app
        .call(
            &owner,
            Method::POST,
            "/api/v1/links",
            Some(json!({"host": "go.example", "slug": "bulk", "target": "https://example.org/0"})),
        )
        .await;
    let id = body(created).await["id"].as_i64().unwrap();
    for edit in 1..=30 {
        let response = app
            .call(
                &owner,
                Method::PATCH,
                &format!("/api/v1/links/{id}"),
                Some(json!({"target": format!("https://example.org/{edit}")})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    // Thirty edits by one actor share one entry per minute that counts them.
    let changes: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT details FROM admin_audit WHERE action = 'link_target_change' ORDER BY id",
    )
    .fetch_all(&app.pool)
    .await
    .unwrap();
    assert!((1..=2).contains(&changes.len()), "{changes:?}");
    let total: i64 = changes
        .iter()
        .map(|(details,)| {
            details
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value["count"].as_i64())
                .unwrap_or(1)
        })
        .sum();
    assert_eq!(total, 30);
    let login = app
        .anonymous(
            "/api/v1/auth/login",
            json!({"username": "Owner", "password": PASSWORD}),
        )
        .await;
    assert_eq!(login.status(), StatusCode::OK);
    // 1,100 unprotected entries later, the destination change and the sign-in remain.
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1100)
         INSERT INTO admin_audit (action, actor, actor_id, outcome)
         SELECT 'monitoring_update', 'admin', 1, 'success' FROM n",
    )
    .execute(&app.pool)
    .await
    .unwrap();
    assert!(app.audit_count("link_target_change").await >= 1);
    let sign_ins: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_audit WHERE action = 'login' AND outcome = 'success'",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(sign_ins, 1);
}

#[tokio::test]
async fn purging_an_empty_history_records_nothing() {
    let app = App::start().await;
    let owner = app.setup().await;
    let created = app
        .call(
            &owner,
            Method::POST,
            "/api/v1/links",
            Some(json!({"host": "go.example", "slug": "empty", "target": "https://example.org/a"})),
        )
        .await;
    let id = body(created).await["id"].as_i64().unwrap();
    let before = app.audit().await.len();
    let purge = app
        .call(
            &owner,
            Method::DELETE,
            &format!("/api/v1/links/{id}/history"),
            None,
        )
        .await;
    assert_eq!(purge.status(), StatusCode::NO_CONTENT);
    assert_eq!(app.audit().await.len(), before);
    assert_eq!(app.security_rows_for("link_history_purge").await, 0);
}

#[tokio::test]
async fn a_failed_reset_keeps_the_staged_restore_and_a_set_aside_one_never_activates() {
    let app = App::start().await;
    let owner = app.setup().await;
    app.stage_restore(&owner).await;
    // A refused password change and a refused recovery leave the staged restore in place.
    let refused = app
        .change_password(
            &owner,
            json!({"current_password": "not-the-password", "password": NEW_PASSWORD}),
        )
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let recovery = app
        .anonymous(
            "/api/v1/auth/recover",
            json!({"token": "0".repeat(64), "password": RECOVERED_PASSWORD}),
        )
        .await;
    assert_eq!(recovery.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(app.restore_status(&owner).await, "pending_restart");
    assert_eq!(app.audit_count("restore_cancel").await, 0);

    // A reset sets the staged restore aside before it commits. If the process stops before the
    // set-aside file is removed, the next start removes it instead of applying it.
    let pending = app.database.with_file_name(format!(
        "{}.restore-pending.sqlite",
        app.database.file_name().unwrap().to_string_lossy()
    ));
    let held = pending.with_file_name(
        pending
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace("pending", "held"),
    );
    assert!(pending.exists(), "{}", pending.display());
    std::fs::rename(&pending, &held).unwrap();
    app.pool.close().await;
    let (_lock, applied) = apply_pending_restore(&app.database).await.unwrap();
    assert_eq!(applied, None);
    assert!(!held.exists());
    let pool = open_database(&app.database).await.unwrap();
    assert!(Auth::new(pool).login("Owner", PASSWORD).await.is_ok());
}

#[tokio::test]
async fn a_wrong_current_password_gets_one_answer_and_keeps_the_session() {
    let app = App::start().await;
    let owner = app.setup().await;
    let key = body(
        app.create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "rotating", "scopes": ["read"]}),
        )
        .await,
    )
    .await;
    let id = key["key"]["id"].as_i64().unwrap();
    let wrong = "not-the-current-password";
    for (path, input) in [
        (
            "/api/v1/auth/password".to_owned(),
            json!({"current_password": wrong, "password": NEW_PASSWORD}),
        ),
        (
            "/api/v1/keys".to_owned(),
            json!({"current_password": wrong, "name": "other", "scopes": ["read"]}),
        ),
        (
            format!("/api/v1/keys/{id}/rotate"),
            json!({"current_password": wrong}),
        ),
        (
            "/api/v1/system/backup/authorize".to_owned(),
            json!({"password": wrong}),
        ),
        (
            "/api/v1/settings/operations/authorize".to_owned(),
            json!({"password": wrong}),
        ),
    ] {
        let response = app.call(&owner, Method::POST, &path, Some(input)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(
            response.headers().get(header::WWW_AUTHENTICATE).is_none(),
            "{path}"
        );
        assert_eq!(
            body(response).await["code"],
            "invalid_current_password",
            "{path}"
        );
    }
    // The session still works, and the refused password change is audited.
    let listed = app.call(&owner, Method::GET, "/api/v1/keys", None).await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert!(
        app.audit()
            .await
            .iter()
            .any(|entry| entry.0 == "password_change" && entry.2 == "rejected")
    );

    // A new password must differ from the current one.
    let unchanged = app
        .change_password(
            &owner,
            json!({"current_password": PASSWORD, "password": PASSWORD}),
        )
        .await;
    assert_eq!(unchanged.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body(unchanged).await["code"], "password_unchanged");
    assert_eq!(
        app.bearer(key["token"].as_str().unwrap()).await,
        StatusCode::OK
    );
    let changed = app
        .change_password(
            &owner,
            json!({"current_password": PASSWORD, "password": NEW_PASSWORD}),
        )
        .await;
    assert_eq!(changed.status(), StatusCode::OK);
    // An ended session is still an authentication problem.
    let ended = app
        .change_password(
            &owner,
            json!({"current_password": NEW_PASSWORD, "password": RECOVERED_PASSWORD}),
        )
        .await;
    assert_eq!(ended.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn keys_of_a_missing_host_return_with_it_and_keys_of_a_deleted_domain_do_not() {
    let app = App::start().await;
    let owner = app.setup().await;
    let bound = body(
        app.create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "bound", "scopes": ["read"], "host": "go.example"}),
        )
        .await,
    )
    .await;
    let token = bound["token"].as_str().unwrap().to_owned();
    let id = bound["key"]["id"].as_i64().unwrap();
    let open = body(
        app.create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "open", "scopes": ["read"]}),
        )
        .await,
    )
    .await;
    let open_token = open["token"].as_str().unwrap().to_owned();
    assert_eq!(bound["key"]["host_unavailable"], false);
    // A host that is neither listed nor managed is refused when the key is written.
    let unknown = app
        .create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "x", "scopes": ["read"], "host": "gone.example"}),
        )
        .await;
    assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body(unknown).await["code"], "invalid_host");

    let router = |hosts: &str| {
        admin_router_with(
            app.pool.clone(),
            PublicHosts::parse(hosts).unwrap(),
            AdminConfig::new(ORIGIN, 8080).unwrap(),
            AdminServices::default(),
        )
    };
    let bearer = |router: Router, token: String| async move {
        send(
            &router,
            Method::GET,
            "/api/v1/links",
            &[("authorization", &format!("Bearer {token}"))],
            None,
            None,
        )
        .await
        .status()
    };
    let browser = [
        ("cookie", owner.cookie.as_str()),
        ("origin", ORIGIN),
        ("x-csrf-token", owner.csrf.as_str()),
    ];
    let flagged = |router: Router| {
        let headers = browser;
        async move {
            let listed =
                body(send(&router, Method::GET, "/api/v1/keys", &headers, None, None).await).await;
            listed["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|key| key["host_unavailable"] == true)
                .map(|key| key["id"].as_i64().unwrap())
                .collect::<Vec<_>>()
        }
    };
    let rotate = |router: Router| {
        let headers = browser;
        async move {
            send(
                &router,
                Method::POST,
                &format!("/api/v1/keys/{id}/rotate"),
                &headers,
                Some(json!({"current_password": PASSWORD})),
                None,
            )
            .await
            .status()
        }
    };
    // The host is missing from PUBLIC_HOSTS, for example after a typo: the bound key is refused,
    // flagged, and not rotated, but nothing is stored.
    let without = router("other.example");
    assert_eq!(
        bearer(without.clone(), token.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        bearer(without.clone(), open_token.clone()).await,
        StatusCode::OK
    );
    assert_eq!(flagged(without.clone()).await, [id]);
    assert_eq!(
        rotate(without.clone()).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let marked: i64 =
        sqlx::query_scalar("SELECT count(*) FROM admin_api_keys WHERE host_removed = 1")
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(marked, 0);
    // Correcting the configuration re-enables the key.
    assert_eq!(app.bearer(&token).await, StatusCode::OK);
    assert!(flagged(app.admin.clone()).await.is_empty());

    // Deleting the domain in the app retires its keys for good, although the host stays in
    // PUBLIC_HOSTS and is served with default settings.
    let deleted = app
        .call(
            &owner,
            Method::DELETE,
            "/api/v1/catalog/domains",
            Some(json!({"host": "go.example", "links": "none", "expected_links": 0})),
        )
        .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(app.bearer(&token).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        bearer(router("go.example"), token.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(app.bearer(&open_token).await, StatusCode::OK);
    assert_eq!(flagged(app.admin.clone()).await, [id]);
    assert_eq!(
        rotate(app.admin.clone()).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

async fn login_from(app: &App, peer: IpAddr, password: &str) -> Response {
    send(
        &app.admin,
        Method::POST,
        "/api/v1/auth/login",
        &[("origin", ORIGIN)],
        Some(json!({"username": "Owner", "password": password})),
        Some(peer),
    )
    .await
}

async fn sign_in_rows(app: &App) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT payload FROM notification_outbox WHERE event = 'sign_in' ORDER BY id",
    )
    .fetch_all(&app.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn new_sign_in_clients_are_notified_once_without_their_address() {
    let app = App::start().await;
    let owner = app.setup().await;
    let first = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));
    // Not selected by default: nothing is queued.
    app.configure_security_webhook(&owner).await;
    assert_eq!(
        login_from(&app, first, PASSWORD).await.status(),
        StatusCode::OK
    );
    assert!(sign_in_rows(&app).await.is_empty());

    let owner =
        session(login_from(&app, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1)), PASSWORD).await).await;
    let selected = app
        .call(
            &owner,
            Method::PATCH,
            "/api/v1/settings/operations",
            Some(json!({"notification_events": ["security", "sign_in"]})),
        )
        .await;
    assert_eq!(selected.status(), StatusCode::OK);
    // The first client is already known; a refused attempt is not a sign-in.
    assert_eq!(
        login_from(&app, first, PASSWORD).await.status(),
        StatusCode::OK
    );
    let second = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 44));
    assert_eq!(
        login_from(&app, second, "wrong-password-example")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(sign_in_rows(&app).await.is_empty());
    for _ in 0..2 {
        assert_eq!(
            login_from(&app, second, PASSWORD).await.status(),
            StatusCode::OK
        );
    }
    let rows = sign_in_rows(&app).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0], r#"{"client":"new"}"#);
    assert!(!rows[0].contains("192.0.2") && !rows[0].contains("Owner"));
}

#[tokio::test]
async fn the_policy_simulator_needs_the_read_scope() {
    let app = App::start().await;
    let owner = app.setup().await;
    let link = body(
        app.call(
            &owner,
            Method::POST,
            "/api/v1/links",
            Some(json!({"host": "go.example", "slug": "simulated", "target": "https://example.com/a"})),
        )
        .await,
    )
    .await;
    let path = format!("/api/v1/links/{}/policy/simulate", link["id"]);
    let draft = json!({"policy": {}});
    let simulate = |scopes: Value| {
        let app = &app;
        let owner = &owner;
        let path = path.clone();
        let draft = draft.clone();
        async move {
            let key = body(
                app.create_key(
                    owner,
                    json!({"current_password": PASSWORD, "name": "simulator", "scopes": scopes}),
                )
                .await,
            )
            .await;
            let token = key["token"].as_str().unwrap();
            send(
                &app.admin,
                Method::POST,
                &path,
                &[("authorization", &format!("Bearer {token}"))],
                Some(draft),
                None,
            )
            .await
        }
    };
    let reader = simulate(json!(["read"])).await;
    assert_eq!(reader.status(), StatusCode::OK);
    assert_eq!(body(reader).await["target"], "https://example.com/a");
    // A write-only key cannot read the destination, so it cannot simulate it either.
    let writer = simulate(json!(["write"])).await;
    assert_eq!(writer.status(), StatusCode::FORBIDDEN);
    assert_eq!(body(writer).await["code"], "insufficient_scope");
    // Other POST routes keep needing the write scope.
    let token = body(
        app.create_key(
            &owner,
            json!({"current_password": PASSWORD, "name": "reader", "scopes": ["read"]}),
        )
        .await,
    )
    .await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let create = send(
        &app.admin,
        Method::POST,
        "/api/v1/links",
        &[("authorization", &format!("Bearer {token}"))],
        Some(json!({"host": "go.example", "slug": "nope", "target": "https://example.com/b"})),
        None,
    )
    .await;
    assert_eq!(create.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn loopback_sessions_use_a_cookie_per_admin_port() {
    let temp = tempfile::tempdir().unwrap();
    let pool = open_database(&temp.path().join("loopback.db"))
        .await
        .unwrap();
    let router = |origin: &str| {
        admin_router_with(
            pool.clone(),
            PublicHosts::parse("localhost").unwrap(),
            AdminConfig::new(origin, 8080).unwrap(),
            AdminServices::default(),
        )
    };
    let token = Auth::new(pool.clone())
        .issue_bootstrap(BootstrapKind::Setup)
        .await
        .unwrap();
    let first = router("http://localhost:8081");
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/auth/setup")
        .header(header::HOST, "localhost:8081")
        .header("origin", "http://localhost:8081")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"token": token, "username": "Owner", "password": PASSWORD}).to_string(),
        ))
        .unwrap();
    let created = first.clone().oneshot(request).await.unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let cookie = created.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cookie.starts_with("shortcircuit_session_8081="), "{cookie}");
    assert!(!cookie.contains("Secure"));
    let pair = cookie.split(';').next().unwrap().to_owned();
    let status = |router: Router, host: &'static str, cookie: String| async move {
        let request = Request::builder()
            .uri("/api/v1/auth/session")
            .header(header::HOST, host)
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap();
        body(router.oneshot(request).await.unwrap()).await["user"].is_object()
    };
    assert!(status(first.clone(), "localhost:8081", pair.clone()).await);
    // A second loopback instance on another port ignores the first one's session cookie.
    assert!(
        !status(
            router("http://localhost:9081"),
            "localhost:9081",
            pair.clone()
        )
        .await
    );
    // The unscoped name from earlier releases is not accepted.
    let legacy = pair.replacen("shortcircuit_session_8081=", "shortcircuit_session=", 1);
    assert!(!status(first, "localhost:8081", legacy).await);
}

#[tokio::test]
async fn the_backup_download_is_a_form_post_and_the_get_route_stays() {
    let app = App::start().await;
    let owner = app.setup().await;
    let authorize = || async {
        let response = app
            .call(
                &owner,
                Method::POST,
                "/api/v1/system/backup/authorize",
                Some(json!({"password": PASSWORD})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    };
    let form_from = |fields: String, origin: &'static str, site: &'static str| {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/system/backup")
            .header(header::HOST, HOST)
            .header("origin", origin)
            .header("cookie", &owner.cookie)
            .header("sec-fetch-site", site)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(fields))
            .unwrap();
        app.admin.clone().oneshot(request)
    };
    let form = |fields: String, origin: &'static str| form_from(fields, origin, "same-origin");
    authorize().await;
    // The token travels in the form, because a native form cannot send the header.
    for (fields, origin, status, code) in [
        (String::new(), ORIGIN, StatusCode::FORBIDDEN, "invalid_csrf"),
        (
            "csrf=0".to_owned(),
            ORIGIN,
            StatusCode::FORBIDDEN,
            "invalid_csrf",
        ),
        (
            format!("csrf={}&csrf={}", owner.csrf, owner.csrf),
            ORIGIN,
            StatusCode::FORBIDDEN,
            "invalid_csrf",
        ),
        (
            format!("csrf={}", owner.csrf),
            "https://evil.example",
            StatusCode::FORBIDDEN,
            "invalid_origin",
        ),
    ] {
        let response = form(fields, origin).await.unwrap();
        assert_eq!(response.status(), status);
        // The interface submits the form into a hidden frame and reads a refusal there, so
        // only the admin origin may frame these answers.
        assert_frameable_by_the_interface_only(&response);
        assert_eq!(body(response).await["code"], code);
    }
    // Browsers send `Origin: null` for a form under `Referrer-Policy: no-referrer`; it counts
    // only for a same-origin request.
    let cross = form_from(format!("csrf={}", owner.csrf), "null", "same-site")
        .await
        .unwrap();
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    assert_eq!(body(cross).await["code"], "invalid_origin");
    let downloaded = form_from(format!("csrf={}", owner.csrf), "null", "same-origin")
        .await
        .unwrap();
    assert_eq!(downloaded.status(), StatusCode::OK);
    assert_frameable_by_the_interface_only(&downloaded);
    assert!(
        downloaded.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );
    // The finished transfer frees its slot, and the grant is used up.
    drop(downloaded);
    let again = form(format!("csrf={}", owner.csrf), ORIGIN).await.unwrap();
    assert_eq!(again.status(), StatusCode::FORBIDDEN);
    // JSON bodies are refused, and the deprecated GET keeps working with a grant.
    authorize().await;
    let json = app
        .call(
            &owner,
            Method::POST,
            "/api/v1/system/backup",
            Some(json!({"csrf": owner.csrf})),
        )
        .await;
    assert_eq!(json.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let get = app
        .call(&owner, Method::GET, "/api/v1/system/backup", None)
        .await;
    assert_eq!(get.status(), StatusCode::OK);
    // The deprecated GET says so and names the form as its successor, also when refused, and
    // keeps the admin frame policy.
    let deprecated = get.headers().clone();
    // The finished transfer frees its slot.
    drop(get);
    let refused = app
        .call(&owner, Method::GET, "/api/v1/system/backup", None)
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    for headers in [&deprecated, refused.headers()] {
        assert_eq!(headers["deprecation"], "@1796083200");
        assert_eq!(
            headers[header::LINK],
            "</api/v1/system/backup>; rel=\"successor-version\""
        );
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    }
    // Other routes keep `DENY` and send no deprecation.
    let session = app
        .call(&owner, Method::GET, "/api/v1/auth/session", None)
        .await;
    assert_eq!(session.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert!(!session.headers().contains_key("deprecation"));
    assert!(
        session.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
}

fn assert_frameable_by_the_interface_only(response: &Response) {
    assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "SAMEORIGIN");
    let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(policy.contains("frame-ancestors 'self'"), "{policy}");
    assert!(
        policy.contains("require-trusted-types-for 'script'"),
        "{policy}"
    );
}

#[tokio::test]
async fn logout_clears_the_browser_cache() {
    let app = App::start().await;
    let owner = app.setup().await;
    let logout = app
        .call(&owner, Method::POST, "/api/v1/auth/logout", None)
        .await;
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);
    assert_eq!(logout.headers()["clear-site-data"], "\"cache\"");
    assert_eq!(
        app.call(&owner, Method::GET, "/api/v1/keys", None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn admin_responses_keep_other_origins_out() {
    let app = App::start().await;
    let owner = app.setup().await;
    for path in ["/api/v1/auth/session", "/api/v1/keys", "/"] {
        let response = app.call(&owner, Method::GET, path, None).await;
        for name in ["cross-origin-opener-policy", "cross-origin-resource-policy"] {
            assert_eq!(response.headers()[name], "same-origin", "{path} {name}");
        }
    }
}

#[tokio::test]
async fn the_admin_policy_requires_trusted_types() {
    let app = App::start().await;
    let owner = app.setup().await;
    let status = app
        .call(&owner, Method::GET, "/api/v1/auth/session", None)
        .await;
    let policy = status.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned();
    // Only the Svelte runtime's policy and the bundled-markup policy may create HTML.
    assert!(policy.ends_with(
        "require-trusted-types-for 'script'; trusted-types svelte-trusted-html shortcircuit-markup"
    ));
    assert!(!policy.contains("'allow-duplicates'"));
}
