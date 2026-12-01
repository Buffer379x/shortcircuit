//! A bounded retry for writes that SQLite refuses with `SQLITE_BUSY` or `SQLITE_LOCKED`.
//!
//! Every connection already waits for the busy timeout before it gives up. Under contention a
//! short write on a request path can still lose, so it is tried again up to three times, after
//! 50, 100, and 200 ms. A retry starts only if it can still end within the total wait, assuming
//! that it waits the full busy timeout. The total wait is `MAX_WAIT` (3 s), or the busy timeout
//! plus `MIN_TURN` if that is longer, so with the default busy timeout of 2 s no write waits more
//! than about 3 s for the lock. Any other error is returned at once, and so is a busy error once
//! no retry fits, so a database that stays busy still refuses the request. Only operations that
//! can safely run again use it.

use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::time::Instant;

const DELAYS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];
/// The longest that one write on a request path waits in total: for its turn or a connection,
/// for the busy timeout of each attempt, and between attempts.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(3);
/// The time left for waiting on a turn or a connection when the busy timeout alone is close to
/// `MAX_WAIT` or longer.
const MIN_TURN: Duration = Duration::from_secs(1);
const SQLITE_BUSY: i32 = 5;
const SQLITE_LOCKED: i32 = 6;

/// The longest busy timeout of the databases this process opened, in milliseconds.
static BUSY_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);

/// Records the busy timeout of an opened database, so a retry knows how long one attempt may
/// wait. The longest value counts.
pub(crate) fn note_busy_timeout(timeout: Duration) {
    let millis = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    BUSY_TIMEOUT_MS.fetch_max(millis, Ordering::Relaxed);
}

/// The wait bound of one write, from its start.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Budget {
    started: Instant,
    total: Duration,
    /// How long one attempt may wait for the database lock.
    attempt: Duration,
}

impl Budget {
    /// The bound for the busy timeout of this process.
    pub(crate) fn start() -> Self {
        Self::for_busy_timeout(Duration::from_millis(
            BUSY_TIMEOUT_MS.load(Ordering::Relaxed),
        ))
    }

    fn for_busy_timeout(attempt: Duration) -> Self {
        Self::new(MAX_WAIT.max(attempt.saturating_add(MIN_TURN)), attempt)
    }

    /// A bound of `total` for attempts that each wait up to `attempt`.
    pub(crate) fn new(total: Duration, attempt: Duration) -> Self {
        Self {
            started: Instant::now(),
            total,
            attempt,
        }
    }

    /// Whether one more attempt after `delay` still ends within the bound, when it may wait as
    /// long as the busy timeout or the longest attempt so far.
    pub(crate) fn fits(&self, delay: Duration, longest: Duration) -> bool {
        self.started.elapsed() + delay + self.attempt.max(longest) <= self.total
    }

    /// When waiting for a turn or a connection must end, so that one attempt still fits.
    pub(crate) fn turn_deadline(&self) -> Instant {
        self.started + self.total.saturating_sub(self.attempt)
    }
}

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
pub(crate) async fn retry_busy<T, F, Fut>(operation: F) -> Result<T, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, sqlx::Error>>,
{
    retry_within(Budget::start(), operation).await
}

async fn retry_within<T, F, Fut>(budget: Budget, mut operation: F) -> Result<T, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, sqlx::Error>>,
{
    let mut delays = DELAYS.into_iter();
    let mut longest = Duration::ZERO;
    loop {
        let attempt = Instant::now();
        let result = operation().await;
        longest = longest.max(attempt.elapsed());
        match result {
            Err(error) if is_busy(&error) => match delays.next() {
                Some(delay) if budget.fits(delay, longest) => {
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
        let budget = || Budget::new(MAX_WAIT, Duration::from_millis(5));
        // Held for longer than every retry: the busy error comes back after three retries.
        let error = retry_within(budget(), attempt).await.unwrap_err();
        assert!(is_busy(&error), "{error}");
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        // Released during the retries: the write succeeds.
        let release = async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            sqlx::raw_sql("COMMIT").execute(&mut other).await.unwrap();
        };
        let (result, ()) = tokio::join!(
            retry_within(budget(), || pool.begin_with("BEGIN IMMEDIATE")),
            release
        );
        result.unwrap().commit().await.unwrap();
    }

    #[tokio::test]
    async fn the_total_wait_includes_the_busy_timeout_of_every_attempt() {
        // Each attempt waits the full busy timeout of 400 ms, as under a long write.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wait.db");
        let busy = Duration::from_millis(400);
        let pool = crate::open_database_with_timeout(&path, busy)
            .await
            .unwrap();
        let mut other = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .busy_timeout(Duration::from_millis(5)),
        )
        .await
        .unwrap();
        sqlx::raw_sql("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .unwrap();
        let attempts = AtomicUsize::new(0);
        let total = Duration::from_secs(1);
        let started = Instant::now();
        let error = retry_within(Budget::new(total, busy), || {
            attempts.fetch_add(1, Ordering::SeqCst);
            sqlx::query("UPDATE notification_state SET audit_cursor = audit_cursor").execute(&pool)
        })
        .await
        .unwrap_err();
        // The second attempt ends after about 850 ms; a third would end after the bound, so
        // the busy error comes back instead.
        assert!(is_busy(&error), "{error}");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() <= total, "{:?}", started.elapsed());

        // With the default busy timeout of 2 s, one write waits at most 3 s, and a longer busy
        // timeout bounds the first attempt alone with a little time for a turn.
        let since = |budget: Budget, elapsed: Duration| Budget {
            started: Instant::now() - elapsed,
            ..budget
        };
        let default = Budget::for_busy_timeout(Duration::from_secs(2));
        assert_eq!(default.total, MAX_WAIT);
        assert_eq!(default.turn_deadline() - default.started, MIN_TURN);
        // After a first attempt that waited the whole busy timeout, no retry fits.
        let waited = since(default, Duration::from_secs(2));
        assert!(!waited.fits(Duration::from_millis(50), Duration::from_secs(2)));
        // After a refusal without a wait, one retry still fits even if it waits.
        let quick = since(default, Duration::from_millis(10));
        assert!(quick.fits(Duration::from_millis(50), Duration::from_millis(1)));
        let long = Budget::for_busy_timeout(Duration::from_secs(10));
        assert_eq!(long.total, Duration::from_secs(11));
        assert!(!since(long, Duration::from_secs(10)).fits(Duration::ZERO, Duration::ZERO));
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
