//! Shared attempt ceilings slow attackers down without locking out clients that have not
//! failed: sign-in, recovery, the admin API, and protected links. Synthetic data only.

use std::net::SocketAddr;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use shortcircuit::{
    AdminConfig, Auth, BootstrapKind, PublicControls, PublicHosts, RateLimit, TrustedProxies,
    admin_router, open_database, public_router_with_controls,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

const ORIGIN: &str = "https://admin.example";
const PASSWORD: &str = "synthetic-owner-password";
const RECOVERED: &str = "synthetic-recovered-password";
const LINK_PASSWORD: &str = "synthetic-link-password";

struct Admin {
    _directory: tempfile::TempDir,
    router: Router,
    pool: SqlitePool,
}

async fn admin(config: AdminConfig) -> Admin {
    let directory = tempfile::tempdir().unwrap();
    let pool = open_database(&directory.path().join("limits.db"))
        .await
        .unwrap();
    let router = admin_router(
        pool.clone(),
        PublicHosts::parse("go.example").unwrap(),
        config,
    );
    Admin {
        _directory: directory,
        router,
        pool,
    }
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
    peer: &str,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "admin.example");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(value) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    router.clone().oneshot(request).await.unwrap()
}

impl Admin {
    /// Creates the administrator and returns the session cookie.
    async fn setup(&self) -> String {
        let token = Auth::new(self.pool.clone())
            .issue_bootstrap(BootstrapKind::Setup)
            .await
            .unwrap();
        let response = send(
            &self.router,
            Method::POST,
            "/api/v1/auth/setup",
            &[("origin", ORIGIN)],
            Some(json!({"token": token, "username": "Owner", "password": PASSWORD})),
            "192.0.2.250:4000",
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    async fn login(&self, password: &str, peer: &str) -> StatusCode {
        send(
            &self.router,
            Method::POST,
            "/api/v1/auth/login",
            &[("origin", ORIGIN)],
            Some(json!({"username": "Owner", "password": password})),
            peer,
        )
        .await
        .status()
    }
}

fn limited(response: &Response) -> bool {
    response.status() == StatusCode::TOO_MANY_REQUESTS
        && response.headers()[header::RETRY_AFTER] == "60"
}

#[tokio::test]
async fn a_sign_in_flood_does_not_lock_out_the_owner_or_recovery() {
    let app = admin(AdminConfig::new(ORIGIN, 8080).unwrap()).await;
    app.setup().await;
    // Without trusted proxies, everyone behind one proxy shares its budget per client.
    let proxy = "192.0.2.10:40000";
    for _ in 0..8 {
        assert_eq!(
            app.login("wrong-password-1", proxy).await,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        app.login(PASSWORD, proxy).await,
        StatusCode::TOO_MANY_REQUESTS
    );

    // Seven more networks with eight failures each fill the process-wide ceiling of 60.
    for client in 1..=7 {
        let peer = format!("198.51.{client}.1:40000");
        for _ in 0..8 {
            let _ = app.login("wrong-password-1", &peer).await;
        }
    }
    // A client that failed cannot continue.
    assert_eq!(
        app.login("wrong-password-1", "198.51.7.1:40000").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // A fresh client with the correct password signs in, more than once.
    for _ in 0..3 {
        assert_eq!(
            app.login(PASSWORD, "203.0.113.200:40000").await,
            StatusCode::OK
        );
    }
    // The CLI recovery token is redeemed during the flood.
    let token = Auth::new(app.pool.clone())
        .issue_bootstrap(BootstrapKind::Recovery)
        .await
        .unwrap();
    let recovery = send(
        &app.router,
        Method::POST,
        "/api/v1/auth/recover",
        &[("origin", ORIGIN)],
        Some(json!({"token": token, "password": RECOVERED})),
        "203.0.113.201:40000",
    )
    .await;
    assert_eq!(recovery.status(), StatusCode::OK);
}

#[tokio::test]
async fn setup_and_recovery_have_only_a_budget_per_client() {
    let app = admin(
        AdminConfig::new(ORIGIN, 8080)
            .unwrap()
            .with_access_controls(
                TrustedProxies::default(),
                RateLimit::new(2, 2).unwrap(),
                RateLimit::SENSITIVE_DEFAULT,
                RateLimit::ADMIN_DEFAULT,
            ),
    )
    .await;
    app.setup().await;
    let wrong = json!({"token": "0".repeat(64), "password": RECOVERED});
    let recover = |peer: &'static str, body: Value| {
        let router = app.router.clone();
        async move {
            send(
                &router,
                Method::POST,
                "/api/v1/auth/recover",
                &[("origin", ORIGIN)],
                Some(body),
                peer,
            )
            .await
        }
    };
    for peer in ["198.51.100.1:1", "198.51.100.2:1", "198.51.100.3:1"] {
        for _ in 0..2 {
            assert_eq!(
                recover(peer, wrong.clone()).await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
    }
    assert!(limited(&recover("198.51.100.1:1", wrong.clone()).await));
    let token = Auth::new(app.pool.clone())
        .issue_bootstrap(BootstrapKind::Recovery)
        .await
        .unwrap();
    let response = recover(
        "203.0.113.5:1",
        json!({"token": token, "password": RECOVERED}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn unauthenticated_requests_do_not_use_the_budget_of_sessions() {
    let app = admin(
        AdminConfig::new(ORIGIN, 8080)
            .unwrap()
            .with_access_controls(
                TrustedProxies::default(),
                RateLimit::PASSWORD_DEFAULT,
                RateLimit::SENSITIVE_DEFAULT,
                RateLimit::new(5, 4000).unwrap(),
            ),
    )
    .await;
    let cookie = app.setup().await;
    let proxy = "192.0.2.10:40000";
    for _ in 0..5 {
        let response = send(&app.router, Method::GET, "/api/v1/links", &[], None, proxy).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = send(&app.router, Method::GET, "/api/v1/links", &[], None, proxy).await;
    assert!(limited(&response));
    // Invalid credentials count as unauthenticated.
    let bogus = format!("__Host-shortcircuit_session={}", "a".repeat(64));
    let response = send(
        &app.router,
        Method::GET,
        "/api/v1/links",
        &[("cookie", &bogus)],
        None,
        proxy,
    )
    .await;
    assert!(limited(&response));
    // The valid session from the same address keeps working.
    for path in ["/api/v1/keys", "/api/v1/links", "/api/v1/auth/session"] {
        let response = send(
            &app.router,
            Method::GET,
            path,
            &[("cookie", &cookie)],
            None,
            proxy,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    // Sign-in has its own budget.
    assert_eq!(app.login(PASSWORD, proxy).await, StatusCode::OK);
}

#[tokio::test]
async fn authenticated_requests_have_a_budget_per_session() {
    let app = admin(
        AdminConfig::new(ORIGIN, 8080)
            .unwrap()
            .with_access_controls(
                TrustedProxies::default(),
                RateLimit::PASSWORD_DEFAULT,
                RateLimit::SENSITIVE_DEFAULT,
                RateLimit::new(3, 4000).unwrap(),
            ),
    )
    .await;
    let cookie = app.setup().await;
    let peer = "192.0.2.20:1";
    for _ in 0..3 {
        let response = send(
            &app.router,
            Method::GET,
            "/api/v1/keys",
            &[("cookie", &cookie)],
            None,
            peer,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let response = send(
        &app.router,
        Method::GET,
        "/api/v1/keys",
        &[("cookie", &cookie)],
        None,
        peer,
    )
    .await;
    assert!(limited(&response));
    // The exhausted session does not use up the unauthenticated budget of its address.
    let response = send(
        &app.router,
        Method::GET,
        "/api/v1/auth/session",
        &[],
        None,
        peer,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

struct Public {
    _directory: tempfile::TempDir,
    router: Router,
}

async fn public(controls: PublicControls, slugs: &[&str]) -> Public {
    let directory = tempfile::tempdir().unwrap();
    let pool = open_database(&directory.path().join("public.db"))
        .await
        .unwrap();
    let hosts = PublicHosts::parse("go.example").unwrap();
    let auth = Auth::new(pool.clone());
    let claim = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
    let session = auth.setup(&claim, "Owner", PASSWORD).await.unwrap();
    let admin = admin_router(
        pool.clone(),
        hosts.clone(),
        AdminConfig::new(ORIGIN, 8080).unwrap(),
    );
    let cookie = format!("__Host-shortcircuit_session={}", session.token);
    let browser = [
        ("cookie", cookie.as_str()),
        ("origin", ORIGIN),
        ("x-csrf-token", session.session.csrf.as_str()),
    ];
    for slug in slugs {
        let response = send(
            &admin,
            Method::POST,
            "/api/v1/links",
            &browser,
            Some(json!({
                "host": "go.example",
                "slug": slug,
                "target": format!("https://example.test/{slug}"),
                "protection": {"one_time": false, "password": LINK_PASSWORD},
            })),
            "192.0.2.250:1",
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    Public {
        _directory: directory,
        router: public_router_with_controls(pool, hosts, 8080, None, controls),
    }
}

impl Public {
    async fn challenge(&self, slug: &str) -> String {
        let mut request = Request::get(format!("/{slug}"))
            .header(header::HOST, "go.example")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.200:1".parse::<SocketAddr>().unwrap()));
        let page = self.router.clone().oneshot(request).await.unwrap();
        let body = to_bytes(page.into_body(), 100_000).await.unwrap();
        std::str::from_utf8(&body)
            .unwrap()
            .split_once("name=\"challenge\" value=\"")
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0
            .to_owned()
    }

    async fn attempt(
        &self,
        slug: &str,
        challenge: &str,
        password: &str,
        peer: &str,
        forwarded: Option<&str>,
    ) -> Response {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("challenge", challenge)
            .append_pair("password", password)
            .finish();
        let mut request = Request::post(format!("/{slug}"))
            .header(header::HOST, "go.example")
            .header(header::ORIGIN, "https://go.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(forwarded) = forwarded {
            request = request.header("x-forwarded-for", forwarded);
        }
        let mut request = request.body(Body::from(body)).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        self.router.clone().oneshot(request).await.unwrap()
    }
}

#[tokio::test]
async fn eight_clients_cannot_lock_every_protected_link() {
    let slugs = [
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
    ];
    let app = public(PublicControls::default(), &slugs).await;
    let mut challenges = Vec::new();
    for slug in slugs {
        challenges.push(app.challenge(slug).await);
    }
    // Eight clients with eight wrong passwords each fill the process-wide ceiling of 60.
    for client in 0..8 {
        let peer = format!("198.51.{client}.1:1");
        for (slug, challenge) in slugs.iter().zip(&challenges) {
            let _ = app
                .attempt(slug, challenge, "wrong-password-1", &peer, None)
                .await;
        }
    }
    let refused = app
        .attempt("alpha", &challenges[0], LINK_PASSWORD, "198.51.0.1:1", None)
        .await;
    assert!(limited(&refused));
    // A ninth client with the correct password still opens every link.
    for (slug, challenge) in slugs.iter().zip(&challenges) {
        let unlocked = app
            .attempt(slug, challenge, LINK_PASSWORD, "203.0.113.9:1", None)
            .await;
        assert_eq!(unlocked.status(), StatusCode::SEE_OTHER, "{slug}");
    }
}

#[tokio::test]
async fn a_full_link_ceiling_still_admits_a_correct_password_from_a_fresh_client() {
    let app = public(PublicControls::default(), &["alpha"]).await;
    let challenge = app.challenge("alpha").await;
    for client in 0..6 {
        let peer = format!("198.51.{client}.1:1");
        for _ in 0..5 {
            let wrong = app
                .attempt("alpha", &challenge, "wrong-password-1", &peer, None)
                .await;
            assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
        }
    }
    let unlocked = app
        .attempt("alpha", &challenge, LINK_PASSWORD, "203.0.113.9:1", None)
        .await;
    assert_eq!(unlocked.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn an_overlong_forwarding_chain_does_not_give_a_visitor_a_second_budget() {
    let controls = PublicControls {
        proxies: TrustedProxies::parse("172.18.0.2").unwrap(),
        ..PublicControls::default()
    };
    let app = public(controls, &["pw"]).await;
    let challenge = app.challenge("pw").await;
    let proxy = "172.18.0.2:5000";
    let mut own = Vec::new();
    for _ in 0..6 {
        let response = app
            .attempt("pw", &challenge, "wrong-guess", proxy, Some("203.0.113.5"))
            .await;
        own.push(response.status().as_u16());
    }
    assert_eq!(own, [403, 403, 403, 403, 403, 429]);
    // The proxy appended the visitor's address last, so a padded chain still names it.
    let padded = format!("{}, 203.0.113.5", "198.51.100.1, ".repeat(200));
    let response = app
        .attempt("pw", &challenge, "wrong-guess", proxy, Some(&padded))
        .await;
    assert!(limited(&response));

    // Unreadable chains share one budget without a reserve, apart from the proxy's own key.
    let mut unreadable = Vec::new();
    for index in 0..6 {
        let chain = format!("198.51.100.{index}, not-an-address");
        let response = app
            .attempt("pw", &challenge, "wrong-guess", proxy, Some(&chain))
            .await;
        unreadable.push(response.status().as_u16());
    }
    assert_eq!(unreadable, [403, 403, 403, 403, 403, 429]);
    let direct = app
        .attempt("pw", &challenge, LINK_PASSWORD, proxy, None)
        .await;
    assert_eq!(direct.status(), StatusCode::SEE_OTHER);
}
