//! Public listener guarantees: inactive links answer exactly like missing paths, recognized
//! previews never use up a visit-limited link, and destinations cannot point back at their own
//! short link.

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use shortcircuit::{
    AdminConfig, Auth, BootstrapKind, PublicHosts, admin_router, open_database, public_router,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

const ORIGIN: &str = "https://admin.example";

struct App {
    _temp: tempfile::TempDir,
    pool: SqlitePool,
    admin: Router,
    public: Router,
    cookie: String,
    csrf: String,
}

impl App {
    async fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_database(&temp.path().join("public.db")).await.unwrap();
        let hosts = PublicHosts::parse("go.example,alt.example").unwrap();
        let admin = admin_router(
            pool.clone(),
            hosts.clone(),
            AdminConfig::new(ORIGIN, 8080).unwrap(),
        );
        let public = public_router(pool.clone(), hosts);
        let auth = Auth::new(pool.clone());
        let claim = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
        let session = auth
            .setup(&claim, "Owner", "synthetic-public-password")
            .await
            .unwrap();
        Self {
            _temp: temp,
            pool,
            admin,
            public,
            cookie: format!("__Host-shortcircuit_session={}", session.token),
            csrf: session.session.csrf,
        }
    }

    async fn api(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "admin.example")
            .header(header::ORIGIN, ORIGIN)
            .header(header::COOKIE, &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.admin.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn link(&self, slug: &str, target: &str, extra: Value) -> i64 {
        let mut body = json!({"host": "go.example", "slug": slug, "target": target});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        let (status, value) = self.api(Method::POST, "/api/v1/links", body).await;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        value["id"].as_i64().unwrap()
    }

    async fn policy(&self, id: i64, policy: Value) {
        let (status, value) = self
            .api(Method::PATCH, &format!("/api/v1/links/{id}/policy"), policy)
            .await;
        assert_eq!(status, StatusCode::OK, "{value}");
    }

    async fn visit(&self, method: Method, path: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "go.example");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.public
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn visits_used(&self, id: i64) -> i64 {
        sqlx::query_scalar("SELECT visits_used FROM link_redirect_policies WHERE link_id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

/// Status, headers, and body: everything a client can observe.
async fn observed(response: Response) -> (StatusCode, HeaderMap, Vec<u8>) {
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

/// A link for each way of being inactive, plus a consumed one-time link and a used-up limit.
async fn inactive_links(app: &App) -> (Vec<&'static str>, i64) {
    app.link(
        "paused",
        "https://example.test/paused",
        json!({"enabled": false}),
    )
    .await;
    let expired = app
        .link("expired", "https://example.test/expired", json!({}))
        .await;
    app.policy(
        expired,
        json!({"status": 302, "expires_at": 1, "noindex": true, "rules": []}),
    )
    .await;
    let future = app
        .link("future", "https://example.test/future", json!({}))
        .await;
    app.policy(
        future,
        json!({"status": 302, "starts_at": 4_000_000_000_i64, "rules": []}),
    )
    .await;
    let used = app
        .link("used", "https://example.test/used", json!({}))
        .await;
    app.policy(used, json!({"status": 302, "max_visits": 1, "rules": []}))
        .await;
    let first = app.visit(Method::GET, "/used", &[]).await;
    assert_eq!(first.status(), StatusCode::FOUND);
    app.link(
        "consumed",
        "https://example.test/consumed",
        json!({"protection": {"one_time": true}}),
    )
    .await;
    sqlx::query(
        "UPDATE link_protection SET consumed = 1
         WHERE link_id = (SELECT id FROM links WHERE slug = 'consumed')",
    )
    .execute(&app.pool)
    .await
    .unwrap();
    (
        vec!["paused", "expired", "future", "used", "consumed"],
        used,
    )
}

#[tokio::test]
async fn inactive_links_answer_every_method_like_a_missing_path() {
    let app = App::start().await;
    app.link("live", "https://example.test/live", json!({}))
        .await;
    let (inactive, used) = inactive_links(&app).await;

    for method in [Method::GET, Method::HEAD, Method::POST] {
        let missing = observed(app.visit(method.clone(), "/nonexistent", &[]).await).await;
        assert_eq!(missing.0, StatusCode::NOT_FOUND, "{method}");
        for slug in &inactive {
            let answer = observed(app.visit(method.clone(), &format!("/{slug}"), &[]).await).await;
            assert_eq!(answer, missing, "{method} /{slug}");
        }
    }
    // A POST to an active link without protection still says that only GET and HEAD apply.
    let live = app.visit(Method::POST, "/live", &[]).await;
    assert_eq!(live.status(), StatusCode::METHOD_NOT_ALLOWED);

    // With a missing-path fallback, GET and HEAD of an inactive link follow it too, without the
    // link's own indexing preference. POST keeps the missing-link page.
    let (status, value) = app
        .api(
            Method::POST,
            "/api/v1/catalog/domains",
            json!({"host": "go.example", "origin": "https://go.example", "enabled": true,
                   "root_target": null, "missing_target": "https://example.test/help"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    for method in [Method::GET, Method::HEAD, Method::POST] {
        let missing = observed(app.visit(method.clone(), "/nonexistent", &[]).await).await;
        let expected = if method == Method::POST {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::FOUND
        };
        assert_eq!(missing.0, expected, "{method}");
        for slug in &inactive {
            let answer = observed(app.visit(method.clone(), &format!("/{slug}"), &[]).await).await;
            assert_eq!(answer, missing, "{method} /{slug}");
            assert!(!answer.1.contains_key("x-robots-tag"));
        }
    }
    let fallback = app.visit(Method::GET, "/paused", &[]).await;
    assert_eq!(
        fallback.headers()[header::LOCATION],
        "https://example.test/help"
    );

    // Answering like a missing path never touches a visit counter or one-time state.
    assert_eq!(app.visits_used(used).await, 1);
    let consumed: bool = sqlx::query_scalar(
        "SELECT consumed FROM link_protection
         WHERE link_id = (SELECT id FROM links WHERE slug = 'consumed')",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!(consumed);
}
