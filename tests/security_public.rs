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

const PREVIEWS: [(&str, &str); 10] = [
    ("sec-purpose", "prefetch"),
    ("sec-purpose", "prefetch;prerender"),
    ("purpose", "prefetch"),
    (
        "user-agent",
        "Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)",
    ),
    ("user-agent", "Twitterbot/1.0"),
    ("user-agent", "facebookexternalhit/1.1"),
    ("user-agent", "Mozilla/5.0 (compatible; Discordbot/2.0)"),
    ("user-agent", "WhatsApp/2.23.20.0 A"),
    ("user-agent", "TelegramBot (like TwitterBot)"),
    ("user-agent", "LinkedInBot/1.0 (compatible; Mozilla/5.0)"),
];

#[tokio::test]
async fn recognized_previews_never_use_up_a_limited_link() {
    let app = App::start().await;
    let limited = app
        .link("limited", "https://example.test/once?a=1#part", json!({}))
        .await;
    app.policy(
        limited,
        json!({"status": 307, "max_visits": 1, "rules": []}),
    )
    .await;

    for header in PREVIEWS {
        let response = app.visit(Method::GET, "/limited", &[header]).await;
        // A browser keeps a successful answer to its prefetch or prerender for the visitor's
        // click, so speculative requests get a status that it discards. Unfurlers get `204`.
        if header.0 == "user-agent" {
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{header:?}");
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
        } else {
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{header:?}"
            );
            assert_eq!(response.headers()[header::RETRY_AFTER], "0");
        }
        assert!(
            !response.headers().contains_key(header::LOCATION),
            "{header:?}"
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }
    // HEAD never counts either.
    let head = app.visit(Method::HEAD, "/limited", &[]).await;
    assert_eq!(head.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(app.visits_used(limited).await, 0);

    // The visitor's own request still redirects exactly once.
    let browser = [(
        "user-agent",
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/140.0 Safari/537.36",
    )];
    let visit = app.visit(Method::GET, "/limited", &browser).await;
    assert_eq!(visit.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        visit.headers()[header::LOCATION],
        "https://example.test/once?a=1#part"
    );
    assert_eq!(app.visits_used(limited).await, 1);
    let again = app.visit(Method::GET, "/limited", &browser).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_prefetch_of_a_limited_link_is_discarded_even_with_an_unfurler_agent() {
    let app = App::start().await;
    let limited = app
        .link("limited", "https://example.test/limited", json!({}))
        .await;
    app.policy(
        limited,
        json!({"status": 302, "max_visits": 2, "rules": []}),
    )
    .await;
    // The speculative header decides: an in-app browser can carry an unfurler marker in its
    // user agent and would keep a `204` for the visitor's navigation.
    for purpose in ["prefetch", "prefetch;prerender", "Prefetch, prerender"] {
        let response = app
            .visit(
                Method::GET,
                "/limited",
                &[
                    ("sec-purpose", purpose),
                    ("user-agent", "WhatsApp/2.23.20.0 A"),
                ],
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{purpose}"
        );
        assert_eq!(response.headers()[header::RETRY_AFTER], "0");
        assert!(!response.headers().contains_key(header::LOCATION));
    }
    // The visitor's navigation after a discarded prefetch redirects and uses one visit.
    let visit = app.visit(Method::GET, "/limited", &[]).await;
    assert_eq!(visit.status(), StatusCode::FOUND);
    assert_eq!(
        visit.headers()[header::LOCATION],
        "https://example.test/limited"
    );
    assert_eq!(app.visits_used(limited).await, 1);
}

#[tokio::test]
async fn previews_of_other_links_behave_as_before() {
    let app = App::start().await;
    app.link("open", "https://example.test/open?x=%2F#frag", json!({}))
        .await;
    app.link(
        "single",
        "https://example.test/single",
        json!({"protection": {"one_time": true}}),
    )
    .await;
    for header in PREVIEWS {
        let open = app.visit(Method::GET, "/open", &[header]).await;
        assert_eq!(open.status(), StatusCode::FOUND, "{header:?}");
        assert_eq!(
            open.headers()[header::LOCATION],
            "https://example.test/open?x=%2F#frag"
        );
        // A one-time link shows its confirmation page and stays available.
        let single = app.visit(Method::GET, "/single", &[header]).await;
        assert_eq!(single.status(), StatusCode::OK, "{header:?}");
        assert!(!single.headers().contains_key(header::LOCATION));
    }
    let consumed: bool = sqlx::query_scalar(
        "SELECT consumed FROM link_protection
         WHERE link_id = (SELECT id FROM links WHERE slug = 'single')",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!(!consumed);
}

#[tokio::test]
async fn destinations_cannot_redirect_back_to_their_own_link() {
    let app = App::start().await;
    let refused = |status: StatusCode, value: &Value| {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(value["code"], "redirect_loop", "{value}");
    };
    for target in [
        "https://go.example/loop",
        "http://GO.EXAMPLE.:80/loop?x=1#again",
        "https://go.example/a/../loop",
    ] {
        let (status, value) = app
            .api(
                Method::POST,
                "/api/v1/links",
                json!({"host": "go.example", "slug": "loop", "target": target}),
            )
            .await;
        refused(status, &value);
    }
    // The same path on another host or port, or a deeper path without forwarding, is a
    // different link.
    app.link("ported", "https://go.example:8443/ported", json!({}))
        .await;
    let id = app
        .link("loop", "https://alt.example/loop", json!({}))
        .await;
    app.link("deeper", "https://go.example/deeper/page", json!({}))
        .await;

    let (status, value) = app
        .api(
            Method::PATCH,
            &format!("/api/v1/links/{id}"),
            json!({"target": "https://go.example/loop"}),
        )
        .await;
    refused(status, &value);

    let policy = format!("/api/v1/links/{id}/policy");
    let (status, value) = app
        .api(
            Method::PATCH,
            &policy,
            json!({"status": 302, "rules": [{"target": "https://go.example/loop",
                   "conditions": [{"type": "device", "value": "mobile"}]}]}),
        )
        .await;
    refused(status, &value);
    let docs = app
        .link("docs", "https://go.example/docs/start", json!({}))
        .await;
    let (status, value) = app
        .api(
            Method::PATCH,
            &format!("/api/v1/links/{docs}/policy"),
            json!({"status": 302, "forward_path": true, "rules": []}),
        )
        .await;
    refused(status, &value);
    // A trailing slash reaches the missing page, not the forwarding link.
    let (status, value) = app
        .api(
            Method::PATCH,
            &format!("/api/v1/links/{docs}"),
            json!({"target": "https://go.example/docs/"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let (status, value) = app
        .api(
            Method::PATCH,
            &format!("/api/v1/links/{docs}/policy"),
            json!({"status": 302, "forward_path": true, "rules": []}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    // With forwarding on, an edit to a path the link would handle is refused.
    let (status, value) = app
        .api(
            Method::PATCH,
            &format!("/api/v1/links/{docs}"),
            json!({"target": "https://go.example/docs/deeper"}),
        )
        .await;
    refused(status, &value);

    let (status, value) = app
        .api(
            Method::POST,
            "/api/v1/exchange/links",
            json!({"version": 1, "preview": true, "items": [
                {"host": "go.example", "slug": "fresh", "target": "https://example.test/",
                 "title": "", "description": "", "tags": [], "enabled": true,
                 "analytics_enabled": true},
                {"host": "go.example", "slug": "self", "target": "https://go.example/self",
                 "title": "", "description": "", "tags": [], "enabled": true,
                 "analytics_enabled": true}]}),
        )
        .await;
    refused(status, &value);
    assert_eq!(value["row"], 2);
    assert_eq!(value["field"], "target");

    // A history revision that names the link itself cannot be restored either.
    let (status, value) = app
        .api(
            Method::PATCH,
            &format!("/api/v1/links/{id}"),
            json!({"target": "https://example.test/next"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let revision: i64 = sqlx::query_scalar(
        "UPDATE link_history SET previous = json_set(previous, '$.value.target',
             'https://go.example/loop')
         WHERE link_id = ? AND action = 'metadata' RETURNING id",
    )
    .bind(id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let (status, value) = app
        .api(
            Method::POST,
            &format!("/api/v1/links/{id}/history/{revision}/restore"),
            json!({}),
        )
        .await;
    refused(status, &value);

    let unchanged: String = sqlx::query_scalar("SELECT target FROM links WHERE id = ?")
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(unchanged, "https://example.test/next");
}
