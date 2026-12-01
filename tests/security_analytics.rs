//! Storage bounds of public analytics: unmatched requests are counted only in the daily totals,
//! detail rows stay within a global budget that one client network cannot use up, and retention
//! clears an expired backlog.

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use serde_json::Value;
use shortcircuit::{
    AdminConfig, Analytics, Auth, BootstrapKind, PublicHosts, admin_router_with_analytics,
    open_database, public_router_with_analytics,
};
use sqlx::SqlitePool;
use tower::ServiceExt;

/// The documented global detail budget per UTC minute.
const DETAIL_ROWS_PER_MINUTE: i64 = 600;
const REQUESTS: i64 = 10_000;

async fn get(router: &Router, path: &str, referrer: &str) -> StatusCode {
    let request = Request::builder()
        .uri(path)
        .header(header::HOST, "go.example")
        .header(
            header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0) Chrome/140.0 Safari/537.36",
        )
        .header(header::REFERER, referrer)
        .body(Body::empty())
        .unwrap();
    router.clone().oneshot(request).await.unwrap().status()
}

async fn summary(admin: &Router, cookie: &str) -> Value {
    let request = Request::builder()
        .uri("/api/v1/analytics/summary?days=1")
        .header(header::HOST, "admin.example")
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    let response = admin.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// How long a background job may go without progress before a test fails. Progress restarts
/// the clock, so a writer on a loaded host passes as long as it keeps moving, and a stuck one
/// still fails.
const STALL: Duration = Duration::from_secs(60);

/// Waits until `sql` returns a value that `done` accepts, and fails when the value stops
/// changing for [`STALL`].
async fn wait_for(pool: &SqlitePool, sql: &'static str, done: impl Fn(i64) -> bool, what: &str) {
    let mut last = count(pool, sql).await;
    let mut moved = Instant::now();
    while !done(last) {
        assert!(moved.elapsed() < STALL, "{what}: no progress at {last}");
        tokio::time::sleep(Duration::from_millis(5)).await;
        let current = count(pool, sql).await;
        if current != last {
            (last, moved) = (current, Instant::now());
        }
    }
}

const DAILY_TOTAL: &str = "SELECT COALESCE(SUM(total), 0) FROM analytics_daily";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_flood_keeps_detail_rows_within_the_budget_and_totals_exact() {
    let temp = tempfile::tempdir().unwrap();
    let pool = open_database(&temp.path().join("flood.db")).await.unwrap();
    sqlx::query("INSERT INTO links (host, slug, target) VALUES ('go.example', 'active', 'https://example.test/')")
        .execute(&pool)
        .await
        .unwrap();
    let auth = Auth::new(pool.clone());
    let claim = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
    let session = auth
        .setup(&claim, "Owner", "synthetic-test-password")
        .await
        .unwrap();
    let cookie = format!("__Host-shortcircuit_session={}", session.token);
    let hosts = PublicHosts::parse("go.example").unwrap();
    let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
    let dropped = analytics.dropped_counter();
    let public = public_router_with_analytics(pool.clone(), hosts.clone(), analytics.clone());
    let admin = admin_router_with_analytics(
        pool.clone(),
        hosts,
        AdminConfig::new("https://admin.example", 8080).unwrap(),
        analytics,
    );

    for index in 0..REQUESTS {
        // Random slugs with long, distinct referrer hosts, then the same active slug.
        let referrer = format!("https://{}.example/", format!("r{index}x").repeat(12));
        let path = format!("/rand{index}x{}", index * 7919);
        assert_eq!(get(&public, &path, &referrer).await, StatusCode::NOT_FOUND);
        assert_eq!(get(&public, "/active", &referrer).await, StatusCode::FOUND);
        // Pace the flood to the writer, so the queue never overflows and totals can be exact.
        if index % 256 == 255 {
            let sent = 2 * (index + 1);
            wait_for(&pool, DAILY_TOTAL, |total| total >= sent, "writer stalled").await;
        }
    }
    wait_for(
        &pool,
        DAILY_TOTAL,
        |total| total >= 2 * REQUESTS,
        "totals incomplete",
    )
    .await;
    let report = summary(&admin, &cookie).await;
    assert_eq!(report["totals"]["redirect"], REQUESTS, "{report}");
    assert_eq!(report["totals"]["missing"], REQUESTS, "{report}");
    assert_eq!(dropped.get(), 0, "the flood was paced to avoid queue drops");
    drop(public);
    drop(admin);
    worker.await.unwrap();

    let details = count(&pool, "SELECT count(*) FROM analytics_events").await;
    let misses = count(
        &pool,
        "SELECT count(*) FROM analytics_events WHERE kind = 'missing'",
    )
    .await;
    assert_eq!(misses, 0, "unmatched requests store no detail rows");
    // The flood may span one minute boundary, so at most two minute budgets apply.
    assert!(
        (1..=2 * DETAIL_ROWS_PER_MINUTE).contains(&details),
        "{details} detail rows for {REQUESTS} redirects"
    );
    assert_eq!(report["dropped"], 0);
    assert_eq!(report["detail_skipped"], REQUESTS - details);
    // Daily totals stay exact for both kinds.
    let daily = count(
        &pool,
        "SELECT SUM(total) FROM analytics_daily WHERE kind IN ('missing', 'redirect')",
    )
    .await;
    assert_eq!(daily, 2 * REQUESTS);
    // High-cardinality referrers of misses are not kept anywhere.
    let referrers = count(
        &pool,
        "SELECT count(DISTINCT referrer) FROM analytics_events WHERE referrer IS NOT NULL",
    )
    .await;
    assert!(referrers <= details);
}

#[tokio::test]
async fn retention_clears_an_expired_backlog_beyond_one_hourly_run() {
    let temp = tempfile::tempdir().unwrap();
    let pool = open_database(&temp.path().join("retention.db"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
         INSERT INTO analytics_events (occurred_at, link_id, host, kind, visit_class, source,
                                       referrer, browser, os, device, traffic_source)
         SELECT unixepoch() - 400 * 86400 + i, NULL, 'go.example', 'blocked', 'unknown',
                'unknown', NULL, 'unknown', 'unknown', 'unknown', 'unknown' FROM n;
         INSERT INTO analytics_events (occurred_at, host, kind, visit_class, source)
             VALUES (unixepoch(), 'go.example', 'blocked', 'unknown', 'unknown');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
    wait_for(
        &pool,
        "SELECT count(*) FROM analytics_events",
        |rows| rows <= 1,
        "expired rows remain",
    )
    .await;
    drop(analytics);
    worker.await.unwrap();
    // The current row is kept.
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM analytics_events WHERE occurred_at >= unixepoch() - 3600"
        )
        .await,
        1
    );
}

async fn visit_from(router: &Router, client: &str) -> StatusCode {
    let mut request = Request::builder()
        .uri("/active")
        .header(header::HOST, "go.example")
        .header(
            header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0) Chrome/140.0 Safari/537.36",
        )
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(client.parse::<SocketAddr>().unwrap()));
    router.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_client_network_cannot_take_every_detail_row() {
    let temp = tempfile::tempdir().unwrap();
    let pool = open_database(&temp.path().join("share.db")).await.unwrap();
    sqlx::query("INSERT INTO links (host, slug, target) VALUES ('go.example', 'active', 'https://example.test/')")
        .execute(&pool)
        .await
        .unwrap();
    let hosts = PublicHosts::parse("go.example").unwrap();
    let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
    let public = public_router_with_analytics(pool.clone(), hosts, analytics.clone());
    // Wait for each round, so the queue never overflows and every visit reaches the budget.
    let settle = |sent: i64| {
        let pool = pool.clone();
        async move { wait_for(&pool, DAILY_TOTAL, |total| total >= sent, "writer stalled").await }
    };
    // Rotating addresses inside one /24 counts as one client network.
    let flood = 2 * DETAIL_ROWS_PER_MINUTE;
    for index in 0..flood {
        let client = format!("198.51.100.{}:4000", index % 250 + 1);
        assert_eq!(visit_from(&public, &client).await, StatusCode::FOUND);
        if index % 200 == 199 {
            settle(index + 1).await;
        }
    }
    // Other networks still get detail rows while the flood lasts.
    for index in 0..100 {
        let client = format!("203.0.{index}.9:4000");
        assert_eq!(visit_from(&public, &client).await, StatusCode::FOUND);
    }
    settle(flood + 100).await;
    drop(public);
    drop(analytics);
    worker.await.unwrap();

    let details = count(&pool, "SELECT count(*) FROM analytics_events").await;
    let redirects = count(
        &pool,
        "SELECT SUM(total) FROM analytics_daily WHERE kind = 'redirect'",
    )
    .await;
    assert_eq!(redirects, flood + 100, "daily totals stay exact");
    // The flooding network got at most half of each minute budget it touched, and the others
    // were recorded as long as no budget was used up. The run may span one minute boundary.
    assert!(
        (100 + DETAIL_ROWS_PER_MINUTE / 2..=100 + DETAIL_ROWS_PER_MINUTE).contains(&details),
        "{details} detail rows"
    );
}
