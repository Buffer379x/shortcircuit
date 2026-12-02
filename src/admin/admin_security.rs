use axum::{
    Extension, Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::StatusCode,
};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::{
    sync::Mutex,
    time::{self, Instant},
};

use crate::{auth::AuthError, store::busy::Budget};

use super::{AppState, KeyCreated, Problem, access::BrowserToken, json_payload, resource_id};

#[derive(Clone, Copy)]
pub(crate) enum AuditAction {
    SetupTokenIssued,
    RecoveryTokenIssued,
    AccountSetup,
    Login,
    AccountRecovery,
    PasswordChange,
    KeyCreate,
    KeyRotate,
    KeyRevoke,
    BackupAuthorize,
    BackupDownload,
    RestoreAuthorize,
    RestoreValidate,
    RestoreStage,
    RestoreCancel,
    RestoreApply,
    MonitoringUpdate,
    DestinationPolicyUpdate,
    DomainDelete,
    OperationsSettingsAuthorize,
    OperationsSettingsUpdate,
    PublicPagesUpdate,
    PublicPagesReset,
    PublicPagesImport,
    LinkTargetChange,
    LinkHistoryPurge,
}

impl AuditAction {
    fn label(self) -> &'static str {
        match self {
            Self::SetupTokenIssued => "setup_token_issued",
            Self::RecoveryTokenIssued => "recovery_token_issued",
            Self::AccountSetup => "account_setup",
            Self::Login => "login",
            Self::AccountRecovery => "account_recovery",
            Self::PasswordChange => "password_change",
            Self::KeyCreate => "key_create",
            Self::KeyRotate => "key_rotate",
            Self::KeyRevoke => "key_revoke",
            Self::BackupAuthorize => "backup_authorize",
            Self::BackupDownload => "backup_download",
            Self::RestoreAuthorize => "restore_authorize",
            Self::RestoreValidate => "restore_validate",
            Self::RestoreStage => "restore_stage",
            Self::RestoreCancel => "restore_cancel",
            Self::RestoreApply => "restore_apply",
            Self::MonitoringUpdate => "monitoring_update",
            Self::DestinationPolicyUpdate => "destination_policy_update",
            Self::DomainDelete => "domain_delete",
            Self::OperationsSettingsAuthorize => "operations_settings_authorize",
            Self::OperationsSettingsUpdate => "operations_settings_update",
            Self::PublicPagesUpdate => "public_pages_update",
            Self::PublicPagesReset => "public_pages_reset",
            Self::PublicPagesImport => "public_pages_import",
            Self::LinkTargetChange => "link_target_change",
            Self::LinkHistoryPurge => "link_history_purge",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AuditActor {
    Admin,
    System,
    ApiKey(i64),
    /// A client that has not signed in, such as a refused sign-in, setup, or recovery attempt.
    Anonymous,
}

impl From<&crate::history::Actor> for AuditActor {
    fn from(actor: &crate::history::Actor) -> Self {
        match actor {
            crate::history::Actor::Admin(_) => Self::Admin,
            crate::history::Actor::ApiKey(id) => Self::ApiKey(*id),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AuditOutcome {
    Success,
    Rejected,
    Failed,
}

impl AuditOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
        }
    }
}

pub(crate) async fn record_audit(
    connection: &mut SqliteConnection,
    action: AuditAction,
    actor: AuditActor,
    object_id: Option<i64>,
    outcome: AuditOutcome,
) -> Result<(), sqlx::Error> {
    record_audit_details(connection, action, actor, object_id, outcome, None).await
}

/// Records an audit entry with a small JSON object of non-secret details, such as a host name
/// and counts. The schema bounds the object to 1,024 bytes.
///
/// The schema aggregates refused entries: another refused entry for the same action and actor
/// in the same minute increments `details.count` of the first one instead of adding a row. It
/// also queues the security notification of the entry in the same statement.
pub(crate) async fn record_audit_details(
    connection: &mut SqliteConnection,
    action: AuditAction,
    actor: AuditActor,
    object_id: Option<i64>,
    outcome: AuditOutcome,
    details: Option<&serde_json::Value>,
) -> Result<(), sqlx::Error> {
    let (actor, actor_id) = match actor {
        AuditActor::Admin => ("admin", Some(1_i64)),
        AuditActor::System => ("system", None),
        AuditActor::ApiKey(id) => ("api_key", Some(id)),
        AuditActor::Anonymous => ("anonymous", None),
    };
    // Entries without details name only the columns that every schema since 17 has, so
    // code that runs against an older schema, such as an upgrade test, keeps working.
    let statement = if details.is_some() {
        "INSERT INTO admin_audit (action, actor, actor_id, object_id, outcome, details)
         VALUES (?, ?, ?, ?, ?, ?)"
    } else {
        "INSERT INTO admin_audit (action, actor, actor_id, object_id, outcome)
         VALUES (?, ?, ?, ?, ?)"
    };
    let mut query = sqlx::query(statement)
        .bind(action.label())
        .bind(actor)
        .bind(actor_id)
        .bind(object_id)
        .bind(outcome.label());
    if let Some(details) = details {
        query = query.bind(details.to_string());
    }
    query.execute(connection).await?;
    Ok(())
}

/// Serializes audit entries written on their own, so concurrent requests take turns instead of
/// competing for the SQLite write lock. Refused entries of one action share a row per minute, so
/// without this they would all contend for that row.
static AUDIT_WRITER: Mutex<()> = Mutex::const_new(());

/// Attempts per entry while the database reports itself busy or locked.
const AUDIT_ATTEMPTS: u32 = 4;
/// The pause before the first retry; it doubles for each further retry.
const AUDIT_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
struct AuditTiming {
    /// The total wait of the entry; `None` uses the bound of `store::busy`.
    budget: Option<Budget>,
    attempts: u32,
    retry_delay: Duration,
}

impl AuditTiming {
    const DEFAULT: Self = Self {
        budget: None,
        attempts: AUDIT_ATTEMPTS,
        retry_delay: AUDIT_RETRY_DELAY,
    };
}

/// Records an audit entry in its own statement. The entry waits for the one audit writer of the
/// process and a connection, and is retried a few times while the database is busy or locked.
/// All of it, including the busy timeout of each attempt, stays within the total wait of
/// [`crate::store::busy`]: about 3 s with the default busy timeout. Any other error, or a
/// database still busy once no attempt fits, is returned, so callers keep refusing the action.
pub(crate) async fn audit_event(
    pool: &SqlitePool,
    action: AuditAction,
    actor: AuditActor,
    object_id: Option<i64>,
    outcome: AuditOutcome,
) -> Result<(), sqlx::Error> {
    write_audit(
        pool,
        &AUDIT_WRITER,
        AuditTiming::DEFAULT,
        action,
        actor,
        object_id,
        outcome,
    )
    .await
}

async fn write_audit(
    pool: &SqlitePool,
    writer: &Mutex<()>,
    timing: AuditTiming,
    action: AuditAction,
    actor: AuditActor,
    object_id: Option<i64>,
    outcome: AuditOutcome,
) -> Result<(), sqlx::Error> {
    let budget = timing.budget.unwrap_or_else(Budget::start);
    let _turn = time::timeout_at(budget.turn_deadline(), writer.lock())
        .await
        .map_err(|_| sqlx::Error::PoolTimedOut)?;
    let mut delay = timing.retry_delay;
    let mut attempt = 1;
    let mut longest = Duration::ZERO;
    loop {
        let started = Instant::now();
        let result = async {
            let mut connection = time::timeout_at(budget.turn_deadline(), pool.acquire())
                .await
                .map_err(|_| sqlx::Error::PoolTimedOut)??;
            record_audit(&mut connection, action, actor, object_id, outcome).await
        }
        .await;
        longest = longest.max(started.elapsed());
        match result {
            Err(error)
                if attempt < timing.attempts
                    && is_contention(&error)
                    && budget.fits(delay, longest) =>
            {
                time::sleep(delay).await;
                delay = delay.saturating_mul(2);
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Whether an error means only that another writer held the database: a pool that had no free
/// connection in time, or SQLite reporting `SQLITE_BUSY` or `SQLITE_LOCKED`. Such a statement
/// did not run, so it can be repeated.
fn is_contention(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::PoolTimedOut) || crate::store::busy::is_busy(error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RotateInput {
    current_password: String,
}

pub(super) async fn rotate_key(
    State(state): State<AppState>,
    Extension(token): Extension<BrowserToken>,
    id: Result<Path<i64>, PathRejection>,
    body: Result<Json<RotateInput>, JsonRejection>,
) -> Result<(StatusCode, Json<KeyCreated>), Problem> {
    let id = resource_id(id)?;
    let input = json_payload(body)?;
    let issued = match state
        .auth
        .rotate_key_with(id, &token.0, &input.current_password, Some(&state.hosts))
        .await
    {
        Ok(issued) => issued,
        Err(error) => {
            let outcome = match error {
                AuthError::IncorrectPassword | AuthError::NotFound | AuthError::Conflict => {
                    Some(AuditOutcome::Rejected)
                }
                AuthError::Unavailable => Some(AuditOutcome::Failed),
                _ => None,
            };
            if let Some(outcome) = outcome {
                audit_event(
                    &state.pool,
                    AuditAction::KeyRotate,
                    AuditActor::Admin,
                    Some(id),
                    outcome,
                )
                .await
                .map_err(|_| Problem::unavailable())?;
            }
            return Err(match error {
                AuthError::Conflict => Problem(StatusCode::CONFLICT, "expired_key"),
                _ => error.into(),
            });
        }
    };
    Ok((
        StatusCode::CREATED,
        Json(KeyCreated {
            key: issued.key,
            token: issued.token,
        }),
    ))
}

const AUDIT_PAGE: i64 = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AuditQuery {
    before: Option<i64>,
    limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct AuditRow {
    id: i64,
    created_at: i64,
    action: String,
    actor: String,
    actor_id: Option<i64>,
    object_id: Option<i64>,
    outcome: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "json_object"
    )]
    details: Option<String>,
}

/// Writes the stored details as the JSON object they hold. The schema accepts only valid JSON
/// objects, so a parse failure cannot occur for stored rows.
fn json_object<S: serde::Serializer>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let parsed = value
        .as_deref()
        .map(serde_json::from_str::<serde_json::Value>)
        .transpose()
        .map_err(serde::ser::Error::custom)?;
    serde::Serialize::serialize(&parsed, serializer)
}

#[derive(Serialize)]
pub(super) struct AuditPage {
    items: Vec<AuditRow>,
    next_before: Option<i64>,
}

pub(super) async fn list_audit(
    State(state): State<AppState>,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<AuditPage>, Problem> {
    let Query(query) = query.map_err(|_| Problem::invalid("invalid_audit_query"))?;
    let limit = query.limit.unwrap_or(AUDIT_PAGE);
    if !(1..=AUDIT_PAGE).contains(&limit) || query.before.is_some_and(|before| before < 1) {
        return Err(Problem::invalid("invalid_audit_query"));
    }
    let mut items = sqlx::query_as::<_, AuditRow>(
        "SELECT id, created_at, action, actor, actor_id, object_id, outcome, details FROM admin_audit
         WHERE id <= ? ORDER BY id DESC LIMIT ?",
    )
    .bind(query.before.map_or(i64::MAX, |id| id - 1))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await
    .map_err(|_| Problem::unavailable())?;
    let next_before = if items.len() > limit as usize {
        items.pop();
        items.last().map(|row| row.id)
    } else {
        None
    };
    Ok(Json(AuditPage { items, next_before }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every action, in declaration order. A new variant fails to compile in the match below
    /// until it is listed here too, so the schema check covers it.
    fn every_action() -> Vec<AuditAction> {
        use AuditAction::*;
        let listed = vec![
            SetupTokenIssued,
            RecoveryTokenIssued,
            AccountSetup,
            Login,
            AccountRecovery,
            PasswordChange,
            KeyCreate,
            KeyRotate,
            KeyRevoke,
            BackupAuthorize,
            BackupDownload,
            RestoreAuthorize,
            RestoreValidate,
            RestoreStage,
            RestoreCancel,
            RestoreApply,
            MonitoringUpdate,
            DestinationPolicyUpdate,
            DomainDelete,
            OperationsSettingsAuthorize,
            OperationsSettingsUpdate,
            PublicPagesUpdate,
            PublicPagesReset,
            PublicPagesImport,
            LinkTargetChange,
            LinkHistoryPurge,
        ];
        for action in &listed {
            match action {
                SetupTokenIssued
                | RecoveryTokenIssued
                | AccountSetup
                | Login
                | AccountRecovery
                | PasswordChange
                | KeyCreate
                | KeyRotate
                | KeyRevoke
                | BackupAuthorize
                | BackupDownload
                | RestoreAuthorize
                | RestoreValidate
                | RestoreStage
                | RestoreCancel
                | RestoreApply
                | MonitoringUpdate
                | DestinationPolicyUpdate
                | DomainDelete
                | OperationsSettingsAuthorize
                | OperationsSettingsUpdate
                | PublicPagesUpdate
                | PublicPagesReset
                | PublicPagesImport
                | LinkTargetChange
                | LinkHistoryPurge => {}
            }
        }
        listed
    }

    #[tokio::test]
    async fn the_schema_accepts_every_audit_action_and_bounds_details() {
        let directory = tempfile::tempdir().unwrap();
        let pool = crate::open_database(&directory.path().join("audit.sqlite"))
            .await
            .unwrap();
        let mut connection = pool.acquire().await.unwrap();
        for action in every_action() {
            record_audit(
                &mut connection,
                action,
                AuditActor::Admin,
                None,
                AuditOutcome::Success,
            )
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", action.label()));
        }
        let details = serde_json::json!({"host": "old.example", "links": 2});
        record_audit_details(
            &mut connection,
            AuditAction::DomainDelete,
            AuditActor::Admin,
            None,
            AuditOutcome::Success,
            Some(&details),
        )
        .await
        .unwrap();
        for invalid in [
            "[]",
            "\"text\"",
            "{",
            &format!("{{\"x\":\"{}\"}}", "a".repeat(1024)),
        ] {
            let rejected = sqlx::query(
                "INSERT INTO admin_audit (action, actor, actor_id, outcome, details)
                 VALUES ('domain_delete', 'admin', 1, 'success', ?)",
            )
            .bind(invalid)
            .execute(&mut *connection)
            .await;
            assert!(rejected.is_err(), "{invalid}");
        }
    }
    #[tokio::test]
    async fn refused_entries_are_aggregated_and_security_entries_outlive_the_trim() {
        let directory = tempfile::tempdir().unwrap();
        let pool = crate::open_database(&directory.path().join("audit.sqlite"))
            .await
            .unwrap();
        let mut connection = pool.acquire().await.unwrap();
        record_audit(
            &mut connection,
            AuditAction::KeyCreate,
            AuditActor::Admin,
            Some(7),
            AuditOutcome::Success,
        )
        .await
        .unwrap();
        // One fixed time keeps the burst in one window.
        let minute: i64 = sqlx::query_scalar("SELECT unixepoch() / 60 * 60")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        for _ in 0..1500 {
            sqlx::query(
                "INSERT INTO admin_audit (created_at, action, actor, actor_id, outcome)
                 VALUES (?, 'operations_settings_update', 'admin', 1, 'rejected')",
            )
            .bind(minute)
            .execute(&mut *connection)
            .await
            .unwrap();
        }
        let refused: Vec<(i64,)> = sqlx::query_as(
            "SELECT json_extract(details, '$.count') FROM admin_audit WHERE outcome = 'rejected'",
        )
        .fetch_all(&mut *connection)
        .await
        .unwrap();
        assert_eq!(refused, [(1500,)]);
        // Unprotected entries are trimmed to 1,000; the key creation stays.
        for _ in 0..1200 {
            record_audit(
                &mut connection,
                AuditAction::MonitoringUpdate,
                AuditActor::Admin,
                None,
                AuditOutcome::Success,
            )
            .await
            .unwrap();
        }
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE action = 'key_create'),
                    count(*) FILTER (WHERE action <> 'key_create') FROM admin_audit",
        )
        .fetch_one(&mut *connection)
        .await
        .unwrap();
        assert_eq!(counts, (1, 1000));
        // After 90 days a security entry counts toward the 1,000 entries again.
        sqlx::query(
            "UPDATE admin_audit SET created_at = unixepoch() - 91 * 86400 WHERE action = 'key_create'",
        )
        .execute(&mut *connection)
        .await
        .unwrap();
        record_audit(
            &mut connection,
            AuditAction::MonitoringUpdate,
            AuditActor::Admin,
            None,
            AuditOutcome::Success,
        )
        .await
        .unwrap();
        let left: i64 =
            sqlx::query_scalar("SELECT count(*) FROM admin_audit WHERE action = 'key_create'")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
        assert_eq!(left, 0);
    }

    async fn contended_database(
        busy: Duration,
    ) -> (
        tempfile::TempDir,
        SqlitePool,
        sqlx::pool::PoolConnection<sqlx::Sqlite>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.db");
        let pool = crate::store::open_database_with_timeout(&path, busy)
            .await
            .unwrap();
        let other = crate::store::open_database(&path).await.unwrap();
        let holder = other.acquire().await.unwrap();
        (directory, pool, holder)
    }

    async fn rejected_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT coalesce(sum(coalesce(json_extract(details, '$.count'), 1)), 0)
             FROM admin_audit WHERE action = 'operations_settings_update' AND outcome = 'rejected'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_briefly_busy_database_delays_the_audit_entry_instead_of_failing_it() {
        // A busy timeout far below the time another writer holds the lock.
        let (_directory, pool, mut holder) = contended_database(Duration::from_millis(20)).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            time::sleep(Duration::from_millis(150)).await;
            sqlx::query("COMMIT").execute(&mut *holder).await.unwrap();
        });
        let writer = std::sync::Arc::new(Mutex::new(()));
        // Several requests at once, as with refused changes from several sessions.
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (pool, writer) = (pool.clone(), writer.clone());
            requests.spawn(async move {
                let timing = AuditTiming {
                    budget: Some(Budget::new(
                        crate::store::busy::MAX_WAIT,
                        Duration::from_millis(20),
                    )),
                    ..AuditTiming::DEFAULT
                };
                write_audit(
                    &pool,
                    &writer,
                    timing,
                    AuditAction::OperationsSettingsUpdate,
                    AuditActor::Admin,
                    None,
                    AuditOutcome::Rejected,
                )
                .await
            });
        }
        let results = requests.join_all().await;
        release.await.unwrap();
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(rejected_count(&pool).await, 8);
    }

    #[tokio::test]
    async fn a_database_that_stays_locked_still_fails_the_audit_entry() {
        let (_directory, pool, mut holder) = contended_database(Duration::from_millis(20)).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let timing = AuditTiming {
            budget: Some(Budget::new(
                Duration::from_millis(300),
                Duration::from_millis(20),
            )),
            ..AuditTiming::DEFAULT
        };
        let started = Instant::now();
        let result = write_audit(
            &pool,
            &Mutex::new(()),
            timing,
            AuditAction::OperationsSettingsUpdate,
            AuditActor::Admin,
            None,
            AuditOutcome::Rejected,
        )
        .await;
        assert!(result.as_ref().is_err_and(is_contention), "{result:?}");
        // Retries stop at the deadline.
        assert!(started.elapsed() < Duration::from_secs(2));
        sqlx::query("ROLLBACK").execute(&mut *holder).await.unwrap();
        assert_eq!(rejected_count(&pool).await, 0);

        // Each attempt waits the whole busy timeout, and the entry still gives up within its
        // total wait, counting the wait for the writer.
        let (_directory, pool, mut holder) = contended_database(Duration::from_millis(400)).await;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let total = Duration::from_secs(1);
        let timing = AuditTiming {
            budget: Some(Budget::new(total, Duration::from_millis(400))),
            ..AuditTiming::DEFAULT
        };
        let started = Instant::now();
        let result = write_audit(
            &pool,
            &Mutex::new(()),
            timing,
            AuditAction::OperationsSettingsUpdate,
            AuditActor::Admin,
            None,
            AuditOutcome::Rejected,
        )
        .await;
        assert!(result.as_ref().is_err_and(is_contention), "{result:?}");
        assert!(started.elapsed() <= total, "{:?}", started.elapsed());
        sqlx::query("ROLLBACK").execute(&mut *holder).await.unwrap();

        // An error other than contention is not retried.
        sqlx::query("DROP TABLE admin_audit")
            .execute(&pool)
            .await
            .unwrap();
        let started = Instant::now();
        let result = write_audit(
            &pool,
            &Mutex::new(()),
            AuditTiming::DEFAULT,
            AuditAction::OperationsSettingsUpdate,
            AuditActor::Admin,
            None,
            AuditOutcome::Rejected,
        )
        .await;
        assert!(result.as_ref().is_err_and(|error| !is_contention(error)));
        assert!(started.elapsed() < AUDIT_RETRY_DELAY);
    }
}
