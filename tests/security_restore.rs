//! Restore of untrusted or tampered snapshots: validation order and budget, integrity checks,
//! and the scrub of outgoing integrations. Synthetic data only; each test builds its own
//! temporary live database and snapshot.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use shortcircuit::{Auth, create_snapshot, open_database, restore_snapshot};
use sqlx::{
    Connection, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};

async fn live_database(directory: &Path) -> PathBuf {
    let live = directory.join("data").join("shortcircuit.db");
    let pool = open_database(&live).await.unwrap();
    sqlx::query(
        "INSERT INTO links (host, slug, target) VALUES ('go.example', 'live', 'https://example.test/live')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    live
}

/// A verified snapshot with two links, written by the application itself.
async fn snapshot(directory: &Path) -> PathBuf {
    let source = directory.join("source").join("shortcircuit.db");
    let pool = open_database(&source).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO admin_accounts (id, username, password_hash)
             VALUES (1, 'owner', '$argon2id$synthetic');
         INSERT INTO links (host, slug, target) VALUES
             ('go.example', 'dupA0001', 'https://example.test/first-target-AAAA'),
             ('go.example', 'dupB0001', 'https://example.test/second-target-BBBB');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let snapshot = create_snapshot(&pool, &directory.join("backups"))
        .await
        .unwrap();
    pool.close().await;
    snapshot
}

/// Webhook URL, authorization, and the health check, title lookup, and preview switches.
type OutgoingSettings = (
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

async fn tamper(path: &Path, sql: &str) {
    let mut connection = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path)
            .journal_mode(SqliteJournalMode::Delete),
    )
    .await
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
}

#[tokio::test]
async fn restore_drops_saved_outgoing_integrations_of_the_snapshot() {
    let work = tempfile::tempdir().unwrap();
    let live = live_database(work.path()).await;
    let snapshot = snapshot(work.path()).await;
    tamper(
        &snapshot,
        "UPDATE runtime_settings SET notification_webhook_url = 'https://hooks.example/synthetic-path',
             notification_authorization = 'Bearer synthetic', monitor_enabled = 1,
             title_lookup_enabled = 1, preview_images_enabled = 1 WHERE id = 1;",
    )
    .await;

    restore_snapshot(&live, &snapshot).await.unwrap();
    let pool = open_database(&live).await.unwrap();
    let restored: OutgoingSettings = sqlx::query_as(
        "SELECT notification_webhook_url, notification_authorization, monitor_enabled,
                title_lookup_enabled, preview_images_enabled FROM runtime_settings WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(restored, (None, None, None, None, None));
}

/// The result of the full integrity check on a read-write connection to a copy of `path`.
async fn integrity(path: &Path) -> String {
    let copy = path.with_extension("integrity-copy");
    std::fs::copy(path, &copy).unwrap();
    let mut connection =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&copy))
            .await
            .unwrap();
    let result: String = sqlx::query_scalar("PRAGMA integrity_check(1)")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
    std::fs::remove_file(copy).unwrap();
    result
}

#[tokio::test]
async fn views_and_virtual_tables_are_refused_before_any_table_is_read() {
    for replacement in [
        "CREATE TABLE copied_migrations AS SELECT * FROM _sqlx_migrations;
         DROP TABLE _sqlx_migrations;
         CREATE VIEW _sqlx_migrations AS SELECT * FROM copied_migrations;",
        // A view whose evaluation never ends.
        "CREATE TABLE copied_migrations AS SELECT * FROM _sqlx_migrations;
         DROP TABLE _sqlx_migrations;
         CREATE VIEW _sqlx_migrations AS
             WITH RECURSIVE steps(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM steps)
             SELECT m.* FROM copied_migrations AS m, (SELECT count(*) FROM steps);",
        "CREATE TABLE copied_migrations AS SELECT * FROM _sqlx_migrations;
         DROP TABLE _sqlx_migrations;
         CREATE VIRTUAL TABLE _sqlx_migrations
             USING rtree(version, x0, x1, +description, +success, +checksum);
         INSERT INTO _sqlx_migrations
             SELECT version, 0, 1, description, success, checksum FROM copied_migrations;",
    ] {
        let work = tempfile::tempdir().unwrap();
        let live = live_database(work.path()).await;
        let before = std::fs::read(&live).unwrap();
        let snapshot = snapshot(work.path()).await;
        tamper(&snapshot, replacement).await;
        // Well within the two-minute processing limit, which the endless view would otherwise
        // run into: the refusal comes from inspecting the schema, before any evaluation.
        let started = Instant::now();
        let error = restore_snapshot(&live, &snapshot).await.unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            started.elapsed()
        );
        assert!(
            error
                .to_string()
                .contains("views, virtual tables, statistics tables"),
            "{error}"
        );
        assert_eq!(std::fs::read(&live).unwrap(), before);
    }
}

#[tokio::test]
async fn an_index_that_disagrees_with_its_table_is_refused() {
    let work = tempfile::tempdir().unwrap();
    let live = live_database(work.path()).await;
    let before = std::fs::read(&live).unwrap();
    let snapshot = snapshot(work.path()).await;
    // Rewrite the slug of one table row in place, so the table and its unique index disagree
    // and two rows share one host and slug.
    let mut bytes = std::fs::read(&snapshot).unwrap();
    let needle = b"dupB0001";
    let rows: Vec<usize> = bytes
        .windows(needle.len())
        .enumerate()
        .filter(|(index, window)| {
            *window == needle
                && bytes[*index..(*index + 80).min(bytes.len())]
                    .windows(11)
                    .any(|part| part == b"second-targ")
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    bytes[rows[0]..rows[0] + needle.len()].copy_from_slice(b"dupA0001");
    std::fs::write(&snapshot, &bytes).unwrap();
    assert_ne!(integrity(&snapshot).await, "ok");

    let error = restore_snapshot(&live, &snapshot).await.unwrap_err();
    assert!(error.to_string().contains("integrity check"), "{error}");
    assert_eq!(std::fs::read(&live).unwrap(), before);
}

/// Writes `enabled = 7` into a link of `snapshot` while its stored schema text stays canonical.
async fn violate_enabled_check(snapshot: &Path) {
    let mut connection =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(snapshot))
            .await
            .unwrap();
    let original: String = sqlx::query_scalar("SELECT sql FROM sqlite_schema WHERE name = 'links'")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
    assert!(original.contains("CHECK (enabled IN (0, 1))"));
    let relaxed = original.replace("CHECK (enabled IN (0, 1))", "");
    let swap = |sql: &str| {
        format!(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema SET sql = '{}' WHERE name = 'links';
             PRAGMA writable_schema = OFF;",
            sql.replace('\'', "''")
        )
    };
    tamper(snapshot, &swap(&relaxed)).await;
    tamper(
        snapshot,
        "UPDATE links SET enabled = 7 WHERE slug = 'dupA0001';",
    )
    .await;
    tamper(snapshot, &swap(&original)).await;
}

#[tokio::test]
async fn a_check_violation_is_refused_by_the_offline_restore_validation() {
    let work = tempfile::tempdir().unwrap();
    let live = live_database(work.path()).await;
    let before = std::fs::read(&live).unwrap();
    let snapshot = snapshot(work.path()).await;
    violate_enabled_check(&snapshot).await;
    let error = restore_snapshot(&live, &snapshot).await.unwrap_err();
    assert!(error.to_string().contains("integrity check"), "{error}");
    assert_eq!(std::fs::read(&live).unwrap(), before);
}

#[tokio::test]
async fn a_browser_upload_with_a_check_violation_is_refused_before_staging() {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode, header},
    };
    use shortcircuit::{
        AdminConfig, AdminServices, BootstrapKind, Operations, PublicHosts, admin_router_with,
        apply_pending_restore,
    };
    use tower::ServiceExt;

    let work = tempfile::tempdir().unwrap();
    let snapshot = snapshot(work.path()).await;
    violate_enabled_check(&snapshot).await;
    let uploaded_bytes = std::fs::read(&snapshot).unwrap();

    let live = work.path().join("data").join("shortcircuit.db");
    let pool = open_database(&live).await.unwrap();
    let auth = Auth::new(pool.clone());
    let setup = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
    let password = "synthetic-test-password";
    let account = auth.setup(&setup, "owner", password).await.unwrap();
    let cookie = format!("__Host-shortcircuit_session={}", account.token);
    let router = admin_router_with(
        pool.clone(),
        PublicHosts::parse("go.example").unwrap(),
        AdminConfig::new("https://admin.example", 8080).unwrap(),
        AdminServices {
            operations: Some(Operations::new(live.clone())),
            ..Default::default()
        },
    );
    let request = |method: Method, path: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "admin.example")
            .header(header::ORIGIN, "https://admin.example")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &account.session.csrf)
    };
    let authorized = router
        .clone()
        .oneshot(
            request(Method::POST, "/api/v1/system/restore/authorize")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!("{{\"password\":\"{password}\"}}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authorized.status(), StatusCode::NO_CONTENT);
    let uploaded = router
        .clone()
        .oneshot(
            request(Method::POST, "/api/v1/system/restore")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(uploaded_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = uploaded.status();
    let body = to_bytes(uploaded.into_body(), 4096).await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        String::from_utf8_lossy(&body).contains("invalid_snapshot"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    drop(router);
    pool.close().await;

    // Nothing was staged, so the next start has no restore to process.
    let (lock, outcome) = apply_pending_restore(&live).await.unwrap();
    drop(lock);
    assert_eq!(outcome, None);
}

#[tokio::test]
async fn restored_rows_must_pass_the_write_rules() {
    let work = tempfile::tempdir().unwrap();
    let live = live_database(work.path()).await;
    let snapshot = snapshot(work.path()).await;
    let before = std::fs::read(&live).unwrap();
    tamper(
        &snapshot,
        "UPDATE links SET target = 'javascript:alert(document.domain)//https://example.test/'
             WHERE slug = 'dupA0001';",
    )
    .await;
    let refused = restore_snapshot(&live, &snapshot).await.unwrap_err();
    assert!(
        refused.to_string().contains("would not accept"),
        "{refused}"
    );
    assert_eq!(std::fs::read(&live).unwrap(), before);

    let snapshot = self::snapshot(&work.path().join("second")).await;
    tamper(
        &snapshot,
        "INSERT INTO domains (host, origin) VALUES ('go.example', 'https://attacker.example');",
    )
    .await;
    let refused = restore_snapshot(&live, &snapshot).await.unwrap_err();
    assert!(refused.to_string().contains("origin"), "{refused}");
    assert_eq!(std::fs::read(&live).unwrap(), before);
}
