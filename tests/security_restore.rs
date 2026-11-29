//! Restore of untrusted or tampered snapshots: validation order and budget, integrity checks,
//! and the scrub of outgoing integrations. Synthetic data only; each test builds its own
//! temporary live database and snapshot.

use std::path::{Path, PathBuf};

use shortcircuit::{create_snapshot, open_database, restore_snapshot};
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
    let restored: (
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT notification_webhook_url, notification_authorization, monitor_enabled,
                title_lookup_enabled, preview_images_enabled FROM runtime_settings WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(restored, (None, None, None, None, None));
}
