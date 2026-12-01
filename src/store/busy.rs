//! A bounded retry for writes that SQLite refuses with `SQLITE_BUSY` or `SQLITE_LOCKED`.
//!
//! Every connection already waits for the busy timeout before it gives up. Under contention a
//! short write on a request path can still lose, so it is tried again up to three times, after
//! 50, 100, and 200 ms, and no retry starts more than five seconds after the first attempt. Any
//! other error is returned at once, and so is a busy error after the last retry, so a real
//! failure still refuses the request. Only operations that can safely run again use it.

use std::{
    future::Future,
    time::{Duration, Instant},
};

const DELAYS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];
const DEADLINE: Duration = Duration::from_secs(5);
const SQLITE_BUSY: i32 = 5;
const SQLITE_LOCKED: i32 = 6;

/// Whether SQLite refused the statement because another connection holds a lock. Extended
/// result codes keep the primary code in the low byte.
pub(crate) fn is_busy(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(database) = error else {
        return false;
    };
    database
        .code()
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| matches!(code & 0xff, SQLITE_BUSY | SQLITE_LOCKED))
}

/// Runs `operation`, and again after a busy or locked refusal, within the bounds above.
pub(crate) async fn retry_busy<T, F, Fut>(mut operation: F) -> Result<T, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, sqlx::Error>>,
{
    let started = Instant::now();
    let mut delays = DELAYS.into_iter();
    loop {
        match operation().await {
            Err(error) if is_busy(&error) => match delays.next() {
                Some(delay) if started.elapsed() + delay <= DEADLINE => {
                    tokio::time::sleep(delay).await;
                }
                _ => return Err(error),
            },
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};

    use super::*;

    async fn database() -> (tempfile::TempDir, sqlx::SqlitePool, SqliteConnection) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("busy.db");
        let pool = crate::open_database_with_timeout(&path, Duration::from_millis(5))
            .await
            .unwrap();
        let other = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .busy_timeout(Duration::from_millis(5)),
        )
        .await
        .unwrap();
        (directory, pool, other)
    }

    #[tokio::test]
    async fn a_short_lock_is_waited_out_and_a_long_one_still_fails() {
        let (_directory, pool, mut other) = database().await;
        sqlx::raw_sql("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .unwrap();
        let attempts = AtomicUsize::new(0);
        let attempt = || {
            attempts.fetch_add(1, Ordering::SeqCst);
            sqlx::query("UPDATE notification_state SET audit_cursor = audit_cursor").execute(&pool)
        };
        // Held for longer than every retry: the busy error comes back after three retries.
        let error = retry_busy(attempt).await.unwrap_err();
        assert!(is_busy(&error), "{error}");
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        // Released during the retries: the write succeeds.
        let release = async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            sqlx::raw_sql("COMMIT").execute(&mut other).await.unwrap();
        };
        let (result, ()) = tokio::join!(retry_busy(|| pool.begin_with("BEGIN IMMEDIATE")), release);
        result.unwrap().commit().await.unwrap();
    }

    #[tokio::test]
    async fn other_errors_are_not_retried() {
        let (_directory, pool, _other) = database().await;
        let attempts = AtomicUsize::new(0);
        let error = retry_busy(|| {
            attempts.fetch_add(1, Ordering::SeqCst);
            sqlx::query("UPDATE notification_state SET audit_cursor = -1").execute(&pool)
        })
        .await
        .unwrap_err();
        assert!(!is_busy(&error));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
