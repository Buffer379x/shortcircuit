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
    AdminConfig, AdminServices, Analytics, Auth, BootstrapKind, ListenerLimits, Monitor, Notifier,
    Operations, OperationsEnvironment, PublicControls, PublicHosts, RateLimit, RuntimeSettings,
    TitleLookup, TrustedProxies, admin_router, admin_router_with, open_database,
    public_router_with_controls, serve_listener,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

const ORIGIN: &str = "https://admin.example";
const PASSWORD: &str = "synthetic-owner-password";
const RECOVERED: &str = "synthetic-recovered-password";
const LINK_PASSWORD: &str = "synthetic-link-password";

/// The limiters use fixed 60 s windows, and these tests verify Argon2 hashes dozens of times
/// each. Run one at a time, so that host load from the others cannot stretch a test past its
/// window.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A valid Argon2id hash with the lowest cost, for tests that verify many passwords within one
/// window. The limiters count attempts and do not depend on the hash cost.
fn cheap_hash(password: &str) -> String {
    use argon2::PasswordHasher as _;
    argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        argon2::Params::new(1024, 1, 1, None).unwrap(),
    )
    .hash_password_with_salt(password.as_bytes(), &[7; 16])
    .unwrap()
    .to_string()
}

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
    let _serial = SERIAL.lock().await;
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
async fn setup_and_recovery_keep_a_budget_per_client() {
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    /// The admin listener of the same installation.
    admin: Router,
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
    // Tests here verify link and admin passwords dozens of times within one 60 s window.
    sqlx::query("UPDATE link_protection SET password_hash = ? WHERE password_hash IS NOT NULL")
        .bind(cheap_hash(LINK_PASSWORD))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE admin_accounts SET password_hash = ?")
        .bind(cheap_hash(PASSWORD))
        .execute(&pool)
        .await
        .unwrap();
    Public {
        _directory: directory,
        router: public_router_with_controls(pool, hosts, 8080, None, controls),
        admin,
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
    let _serial = SERIAL.lock().await;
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
async fn a_link_password_earns_no_known_reserve_for_other_links_or_the_admin() {
    let _serial = SERIAL.lock().await;
    let fillers = ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7"];
    let slugs: Vec<&str> = ["alpha", "beta"].into_iter().chain(fillers).collect();
    let app = public(PublicControls::default(), &slugs).await;
    // Ten addresses of one network know the shared password of `alpha`.
    let visitors: Vec<String> = (10..20)
        .map(|host| format!("198.51.100.{host}:1"))
        .collect();
    let alpha = app.challenge("alpha").await;
    for visitor in &visitors {
        let unlocked = app
            .attempt("alpha", &alpha, LINK_PASSWORD, visitor, None)
            .await;
        assert_eq!(unlocked.status(), StatusCode::SEE_OTHER);
    }
    // Eight networks fill the process-wide ceiling of 60 with failures on other links. Signed
    // form values expire after five minutes, so each phase fetches its own.
    let mut challenges = std::collections::HashMap::new();
    for slug in fillers {
        challenges.insert(slug, app.challenge(slug).await);
    }
    let mut failed = 0;
    for client in 0..8 {
        let peer = format!("203.0.{client}.1:1");
        for slug in fillers {
            let wrong = app
                .attempt(slug, &challenges[slug], "wrong-password-1", &peer, None)
                .await;
            if wrong.status() == StatusCode::FORBIDDEN {
                failed += 1;
            }
        }
    }
    assert!(failed >= 60, "{failed}");
    // On `beta` they are unknown clients: their network gets the two reserve attempts that
    // any network gets, not the eight of the pool of known clients.
    let beta = app.challenge("beta").await;
    let mut admitted = 0;
    for visitor in &visitors {
        let response = app
            .attempt("beta", &beta, "wrong-password-1", visitor, None)
            .await;
        if response.status() == StatusCode::FORBIDDEN {
            admitted += 1;
        } else {
            assert!(limited(&response));
        }
    }
    assert_eq!(admitted, 2);

    // The admin sign-in limiter has its own list: the link password made nobody known there.
    let mut failed = 0;
    for client in 1..=8 {
        let peer = format!("192.0.{client}.1:40000");
        for _ in 0..8 {
            let wrong = send(
                &app.admin,
                Method::POST,
                "/api/v1/auth/login",
                &[("origin", ORIGIN)],
                Some(json!({"username": "Owner", "password": "wrong-password-1"})),
                &peer,
            )
            .await;
            if wrong.status() == StatusCode::UNAUTHORIZED {
                failed += 1;
            }
        }
    }
    assert!(failed >= 60, "{failed}");
    let mut admitted = 0;
    for visitor in &visitors {
        let peer = visitor.replace(":1", ":40000");
        let response = send(
            &app.admin,
            Method::POST,
            "/api/v1/auth/login",
            &[("origin", ORIGIN)],
            Some(json!({"username": "Owner", "password": "wrong-password-1"})),
            &peer,
        )
        .await;
        if response.status() == StatusCode::UNAUTHORIZED {
            admitted += 1;
        } else {
            assert!(limited(&response));
        }
    }
    assert_eq!(admitted, 2);
}

#[tokio::test]
async fn a_full_link_ceiling_still_admits_a_correct_password_from_a_fresh_client() {
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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

#[tokio::test]
async fn setup_and_recovery_have_a_failure_ceiling_with_a_reserve() {
    let _serial = SERIAL.lock().await;
    let app = admin(AdminConfig::new(ORIGIN, 8080).unwrap()).await;
    app.setup().await;
    let wrong = json!({"token": "0".repeat(64), "password": RECOVERED});
    // Without a pending token, attempts are refused without reading the body.
    let refused = send(
        &app.router,
        Method::POST,
        "/api/v1/auth/recover",
        &[("origin", ORIGIN)],
        Some(json!({"not": "a recovery request"})),
        "198.51.100.1:1",
    )
    .await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    // 75 networks with 8 failures each fill the process ceiling of 600.
    for client in 0..75 {
        let peer = format!("10.{client}.0.1:1");
        for _ in 0..8 {
            let _ = send(
                &app.router,
                Method::POST,
                "/api/v1/auth/recover",
                &[("origin", ORIGIN)],
                Some(wrong.clone()),
                &peer,
            )
            .await;
        }
    }
    let token = Auth::new(app.pool.clone())
        .issue_bootstrap(BootstrapKind::Recovery)
        .await
        .unwrap();
    // A client that failed waits; a fresh client redeems the token from the reserve.
    let failed = send(
        &app.router,
        Method::POST,
        "/api/v1/auth/recover",
        &[("origin", ORIGIN)],
        Some(json!({"token": token, "password": RECOVERED})),
        "10.0.0.1:1",
    )
    .await;
    assert!(limited(&failed));
    let recovered = send(
        &app.router,
        Method::POST,
        "/api/v1/auth/recover",
        &[("origin", ORIGIN)],
        Some(json!({"token": token, "password": RECOVERED})),
        "203.0.113.7:1",
    )
    .await;
    assert_eq!(recovered.status(), StatusCode::OK);
}

#[tokio::test]
async fn malformed_credentials_count_as_unauthenticated_before_routing() {
    let _serial = SERIAL.lock().await;
    let app = admin(
        AdminConfig::new(ORIGIN, 8080)
            .unwrap()
            .with_access_controls(
                TrustedProxies::default(),
                RateLimit::PASSWORD_DEFAULT,
                RateLimit::SENSITIVE_DEFAULT,
                RateLimit::new(4, 4000).unwrap(),
            ),
    )
    .await;
    let cookie = app.setup().await;
    let peer = "192.0.2.30:1";
    let upper = format!("__Host-shortcircuit_session={}", "A".repeat(64));
    let short = "__Host-shortcircuit_session=abc".to_owned();
    let bearer_without_id = format!("Bearer {}", "a".repeat(64));
    let padded_id = format!("Bearer 01.{}", "a".repeat(64));
    let malformed: [(&str, &str); 4] = [
        ("cookie", &upper),
        ("cookie", &short),
        ("authorization", &bearer_without_id),
        ("authorization", &padded_id),
    ];
    for (name, value) in malformed {
        let response = send(
            &app.router,
            Method::POST,
            "/api/v1/links",
            &[(name, value), ("origin", ORIGIN)],
            Some(json!({"target": "https://example.test/"})),
            peer,
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{name}: {value}"
        );
    }
    // The four malformed requests used the unauthenticated budget of this address.
    let response = send(&app.router, Method::GET, "/api/v1/links", &[], None, peer).await;
    assert!(limited(&response));
    let response = send(
        &app.router,
        Method::POST,
        "/api/v1/links",
        &[("authorization", &padded_id), ("origin", ORIGIN)],
        Some(json!({"target": "https://example.test/"})),
        peer,
    )
    .await;
    assert!(limited(&response));
    // A valid session from the same address is unaffected.
    let response = send(
        &app.router,
        Method::GET,
        "/api/v1/links",
        &[("cookie", &cookie)],
        None,
        peer,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// Every mutating admin API route outside sign-in, setup, and recovery requires credentials,
/// so the pass-through for credentialed requests in the API budget cannot reach a side effect
/// without authentication.
#[tokio::test]
async fn no_mutating_api_route_outside_sign_in_accepts_anonymous_requests() {
    let _serial = SERIAL.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("routes.db");
    let pool = open_database(&database).await.unwrap();
    let settings = RuntimeSettings::load(&pool, OperationsEnvironment::from_env(|_| None).unwrap())
        .await
        .unwrap();
    let notifier = Notifier::new(&settings);
    let (analytics, _writer) = Analytics::start(pool.clone()).await.unwrap();
    let router = admin_router_with(
        pool.clone(),
        PublicHosts::parse("go.example").unwrap(),
        AdminConfig::new(ORIGIN, 8080)
            .unwrap()
            .with_access_controls(
                TrustedProxies::default(),
                RateLimit::PASSWORD_DEFAULT,
                RateLimit::SENSITIVE_DEFAULT,
                RateLimit::new(100_000, 100_000).unwrap(),
            ),
        AdminServices {
            analytics: Some(analytics),
            operations: Some(Operations::new(database.clone()).with_settings(settings.clone())),
            monitor: Some(Monitor::new(&settings, notifier.clone())),
            titles: Some(TitleLookup::new(&settings)),
            notifications: Some(notifier),
            runtime_settings: Some(settings),
        },
    );
    let specification: Value = serde_json::from_str(include_str!("../docs/openapi.json")).unwrap();
    let entry = [
        "/api/v1/auth/setup",
        "/api/v1/auth/login",
        "/api/v1/auth/recover",
    ];
    let mut checked = 0;
    for (path, operations) in specification["paths"].as_object().unwrap() {
        for method in ["post", "put", "patch", "delete"] {
            if operations.get(method).is_none() || entry.contains(&path.as_str()) {
                continue;
            }
            let concrete = path
                .split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        "1"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            let response = send(
                &router,
                method.to_uppercase().parse().unwrap(),
                &concrete,
                &[("origin", ORIGIN)],
                Some(json!({})),
                "192.0.2.40:1",
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path} answers without credentials"
            );
            checked += 1;
        }
    }
    assert!(checked > 30, "{checked} routes checked");
}

#[tokio::test]
async fn neighbors_cannot_use_up_the_reserve_of_a_known_client() {
    let _serial = SERIAL.lock().await;
    let app = admin(AdminConfig::new(ORIGIN, 8080).unwrap()).await;
    app.setup().await;
    // The owner signed in from this address before, so it is known.
    let owner = "198.51.100.210:40000";
    assert_eq!(app.login(PASSWORD, owner).await, StatusCode::OK);
    // The checks below must fit in one 60 s window, so the refused attempts verify a cheap hash.
    sqlx::query("UPDATE admin_accounts SET password_hash = ?")
        .bind(cheap_hash(PASSWORD))
        .execute(&app.pool)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    // Eight networks with eight failures each fill the ceiling of 60.
    for client in 1..=8 {
        let peer = format!("203.0.{client}.1:40000");
        for _ in 0..8 {
            let _ = app.login("wrong-password-1", &peer).await;
        }
    }
    // Attackers in the owner's /24 use up that network's reserve for unknown clients.
    for (host, status) in [
        (1, StatusCode::UNAUTHORIZED),
        (2, StatusCode::UNAUTHORIZED),
        (3, StatusCode::TOO_MANY_REQUESTS),
        (4, StatusCode::TOO_MANY_REQUESTS),
    ] {
        let peer = format!("198.51.100.{host}:40000");
        assert_eq!(app.login("wrong-password-1", &peer).await, status, "{peer}");
    }
    // A neighbor that never signed in waits for the next window, but the known owner still
    // signs in with the correct password, more than once.
    assert_eq!(
        app.login(PASSWORD, "198.51.100.200:40000").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(app.login(PASSWORD, owner).await, StatusCode::OK);
    assert_eq!(app.login(PASSWORD, owner).await, StatusCode::OK);
    // A known client that fails gets no more than one reserve attempt.
    assert_eq!(
        app.login("wrong-password-1", owner).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.login(PASSWORD, owner).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Everything above ran in one window, so no assertion saw a fresh budget.
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
}

#[tokio::test]
async fn request_heads_the_parser_refuses_count_as_unauthenticated() {
    let _serial = SERIAL.lock().await;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let directory = tempfile::tempdir().unwrap();
    let pool = open_database(&directory.path().join("parser.db"))
        .await
        .unwrap();
    let config = AdminConfig::new(ORIGIN, 8080)
        .unwrap()
        .with_access_controls(
            TrustedProxies::NONE,
            RateLimit::PASSWORD_DEFAULT,
            RateLimit::SENSITIVE_DEFAULT,
            RateLimit::new(3, 100).unwrap(),
        );
    let limits = ListenerLimits::new("admin", std::time::Duration::from_secs(5), 16)
        .unwrap()
        .with_malformed_requests(config.malformed_requests());
    let router = admin_router(pool, PublicHosts::parse("go.example").unwrap(), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve_listener(listener, router, limits, async move {
        let _ = stopped.wait_for(|stopped| *stopped).await;
    }));
    let exchange = |head: &'static [u8]| async move {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(head).await.unwrap();
        let mut response = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_end(&mut response),
        )
        .await;
        String::from_utf8_lossy(&response).into_owned()
    };
    const CONTROL: &[u8] =
        b"GET /api/v1/auth/session HTTP/1.1\r\nHost: admin.example\r\nCookie: a\x01b\r\nConnection: close\r\n\r\n";
    const PLAIN: &[u8] =
        b"GET /api/v1/auth/session HTTP/1.1\r\nHost: admin.example\r\nConnection: close\r\n\r\n";
    // The parser answers `400` itself, before any route; each one still counts.
    for _ in 0..3 {
        assert!(exchange(CONTROL).await.starts_with("HTTP/1.1 400"));
    }
    let limited = exchange(PLAIN).await;
    assert!(limited.starts_with("HTTP/1.1 429"), "{limited}");
    stop.send_replace(true);
    server.await.unwrap().unwrap();
}
