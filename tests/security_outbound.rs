//! Outgoing requests: the address and destination policies, the failure codes that
//! administrators see, and the outbound configuration that the container provides.
//!
//! Every destination here is refused before a connection opens. Run the suite without network
//! access anyway; a regression would try to connect.

use std::{collections::HashMap, path::Path};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use shortcircuit::{
    AdminConfig, AdminServices, Auth, BootstrapKind, Monitor, Notifier, Operations,
    OperationsEnvironment, PublicHosts, RateLimit, RuntimeSettings, TitleLookup, TrustedProxies,
    admin_router_with, open_database,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

const ORIGIN: &str = "https://admin.example";
const HOST: &str = "admin.example";
const PASSWORD: &str = "synthetic-admin-password";

struct App {
    temp: tempfile::TempDir,
    admin: Router,
    pool: SqlitePool,
    cookie: String,
    csrf: String,
}

fn environment(container: &[(&str, &str)]) -> Result<OperationsEnvironment, String> {
    let values: HashMap<String, String> = container
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    OperationsEnvironment::from_env(move |name| values.get(name).cloned())
}

impl App {
    async fn start(container: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        Self::start_in(temp, container).await
    }

    async fn start_in(temp: tempfile::TempDir, container: &[(&str, &str)]) -> Self {
        let database = temp.path().join("outbound.db");
        let pool = open_database(&database).await.unwrap();
        let settings = RuntimeSettings::load(&pool, environment(container).unwrap())
            .await
            .unwrap();
        let notifier = Notifier::new(&settings);
        let admin = admin_router_with(
            pool.clone(),
            PublicHosts::parse("go.example").unwrap(),
            AdminConfig::new(ORIGIN, 8080)
                .unwrap()
                .with_access_controls(
                    TrustedProxies::default(),
                    RateLimit::PASSWORD_DEFAULT,
                    RateLimit::SENSITIVE_DEFAULT,
                    RateLimit::new(5_000, 5_000).unwrap(),
                ),
            AdminServices {
                operations: Some(Operations::new(database).with_settings(settings.clone())),
                monitor: Some(Monitor::new(&settings, notifier.clone())),
                titles: Some(TitleLookup::new(&settings)),
                notifications: Some(notifier),
                runtime_settings: Some(settings),
                ..AdminServices::default()
            },
        );
        let token = Auth::new(pool.clone())
            .issue_bootstrap(BootstrapKind::Setup)
            .await
            .unwrap();
        let response = send(
            &admin,
            Method::POST,
            "/api/v1/auth/setup",
            &[("origin", ORIGIN)],
            Some(json!({"token": token, "username": "Owner", "password": PASSWORD})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let csrf = body(response).await["csrf"].as_str().unwrap().to_owned();
        Self {
            temp,
            admin,
            pool,
            cookie,
            csrf,
        }
    }

    async fn call(&self, method: Method, path: &str, input: Option<Value>) -> (StatusCode, Value) {
        let headers = [
            ("cookie", self.cookie.as_str()),
            ("origin", ORIGIN),
            ("x-csrf-token", self.csrf.as_str()),
        ];
        let response = send(&self.admin, method, path, &headers, input).await;
        let status = response.status();
        (status, body(response).await)
    }

    async fn link(&self, slug: &str, target: &str) -> i64 {
        let (status, value) = self
            .call(
                Method::POST,
                "/api/v1/links",
                Some(json!({"host": "go.example", "slug": slug, "target": target})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        value["id"].as_i64().unwrap()
    }

    /// Saves a webhook URL with a fresh password confirmation and returns the settings.
    async fn save_webhook(&self, url: &str) -> Value {
        let (status, _) = self
            .call(
                Method::POST,
                "/api/v1/settings/operations/authorize",
                Some(json!({"password": PASSWORD})),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, settings) = self
            .call(
                Method::PATCH,
                "/api/v1/settings/operations",
                Some(json!({"notification_webhook_url": url})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{settings}");
        settings
    }

    /// Enrolls a link and checks it once. Returns the stored status and failure code.
    async fn check(&self, id: i64) -> (String, Option<String>) {
        let (status, _) = self
            .call(
                Method::PATCH,
                &format!("/api/v1/monitoring/links/{id}"),
                Some(json!({"enabled": true})),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, value) = self
            .call(
                Method::POST,
                &format!("/api/v1/monitoring/links/{id}/check"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        (
            value["status"].as_str().unwrap().to_owned(),
            value["failure"].as_str().map(str::to_owned),
        )
    }
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    input: Option<Value>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = match input {
        Some(input) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(input.to_string())),
        None => builder.body(Body::empty()),
    };
    router.clone().oneshot(request.unwrap()).await.unwrap()
}

async fn body(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn health_checks_refuse_denied_networks_before_connecting() {
    let app = App::start(&[
        ("MONITOR_ENABLED", "true"),
        ("OUTBOUND_DENY_NETWORKS", "93.184.216.0/24, 2606:4700::/32"),
    ])
    .await;
    for (slug, target) in [
        ("v4", "http://93.184.216.34/"),
        ("v6", "https://[2606:4700::1111]/"),
        ("mapped", "http://[::ffff:93.184.216.34]/"),
    ] {
        let id = app.link(slug, target).await;
        assert_eq!(
            app.check(id).await,
            ("unknown".to_owned(), Some("blocked".to_owned())),
            "{target}"
        );
    }
}

#[test]
fn the_deny_list_and_connector_ranges_are_checked_at_startup() {
    for invalid in ["93.184.216.0/33", "not-a-network", "0.0.0.0/0"] {
        let error = environment(&[("OUTBOUND_DENY_NETWORKS", invalid)])
            .err()
            .unwrap_or_else(|| panic!("{invalid} accepted"));
        assert!(error.contains("OUTBOUND_DENY_NETWORKS"), "{error}");
    }
    let many = vec!["198.51.7.1"; 65].join(",");
    assert!(environment(&[("OUTBOUND_DENY_NETWORKS", many.as_str())]).is_err());
    assert!(environment(&[("OUTBOUND_DENY_NETWORKS", "")]).is_ok());

    for networks in [
        "8.0.0.0/8",
        "93.184.216.0/24",
        "255.0.0.0/8",
        "0.1.0.0/16",
        "2001:db8::/32",
        "10.0.0.0/8,2606:4700::/32",
    ] {
        let error = environment(&[
            ("NOTIFICATION_CONNECTOR_ORIGIN", "https://hooks.lan"),
            ("NOTIFICATION_CONNECTOR_NETWORKS", networks),
        ])
        .err()
        .unwrap_or_else(|| panic!("{networks} accepted"));
        assert!(error.contains("192.168.0.0/16"), "{error}");
    }
    for networks in ["10.20.0.0/16", "172.16.0.0/12,100.64.0.0/10", "fd00:1::/32"] {
        assert!(
            environment(&[
                ("NOTIFICATION_CONNECTOR_ORIGIN", "https://hooks.lan"),
                ("NOTIFICATION_CONNECTOR_NETWORKS", networks),
            ])
            .is_ok(),
            "{networks}"
        );
    }
}

#[tokio::test]
async fn refused_and_unresolvable_names_share_one_failure_code() {
    let app = App::start(&[("MONITOR_ENABLED", "true")]).await;
    // A refused address says nothing about the destination's health.
    for (slug, target) in [
        ("private", "http://10.0.0.1/"),
        ("loopback", "http://127.0.0.1/"),
        ("local", "http://printer.local/"),
    ] {
        let id = app.link(slug, target).await;
        assert_eq!(
            app.check(id).await,
            ("unknown".to_owned(), Some("blocked".to_owned())),
            "{target}"
        );
    }
    // A name that does not resolve reports the same failure code, but it still counts as a
    // failed check, so dead domains are found.
    let id = app
        .link("missing", "http://name-that-does-not-exist.invalid/")
        .await;
    assert_eq!(
        app.check(id).await,
        ("warning".to_owned(), Some("blocked".to_owned()))
    );
}

#[tokio::test]
async fn health_checks_apply_the_destination_policy() {
    let app = App::start(&[("MONITOR_ENABLED", "true")]).await;
    // Saved before the block rule existed, so the write check did not refuse it.
    let id = app.link("old", "http://blocked.example/page").await;
    let (status, value) = app
        .call(
            Method::PATCH,
            "/api/v1/destination-policy",
            Some(json!({
                "enabled": true,
                "rules": [{"host": "blocked.example", "action": "block"}]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(
        app.check(id).await,
        ("unknown".to_owned(), Some("policy".to_owned()))
    );
}

fn header_file(directory: &Path) -> String {
    let path = directory.join("authorization");
    std::fs::write(&path, "Bearer synthetic-container-token").unwrap();
    path.to_str().unwrap().to_owned()
}

#[tokio::test]
async fn the_container_header_is_not_sent_to_a_webhook_saved_for_another_origin() {
    let temp = tempfile::tempdir().unwrap();
    let header = header_file(temp.path());
    let app = App::start_in(
        temp,
        &[
            ("NOTIFICATION_WEBHOOK_URL", "https://hooks.example/notify"),
            ("NOTIFICATION_WEBHOOK_AUTHORIZATION_FILE", header.as_str()),
        ],
    )
    .await;
    let authorization = |settings: &Value| settings["notification_authorization"].clone();
    let (_, settings) = app
        .call(Method::GET, "/api/v1/settings/operations", None)
        .await;
    assert_eq!(authorization(&settings)["configured"], true);
    assert_eq!(authorization(&settings)["source"], "container");

    let other = app.save_webhook("https://collector.example/hook").await;
    assert_eq!(authorization(&other)["configured"], false);
    assert_eq!(authorization(&other)["source"], "default");
    assert_eq!(authorization(&other)["container_configured"], true);
    assert_eq!(
        other["notification_webhook"]["origin"],
        "https://collector.example"
    );

    let same = app.save_webhook("https://hooks.example/other-path").await;
    assert_eq!(authorization(&same)["configured"], true);
    assert_eq!(authorization(&same)["source"], "container");
    assert!(!same.to_string().contains("synthetic-container-token"));
    let saved: Option<String> =
        sqlx::query_scalar("SELECT notification_authorization FROM runtime_settings")
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(saved, None);
    assert!(app.temp.path().join("authorization").exists());
}
