use std::{fmt, sync::Arc};

use argon2::{
    Algorithm, Argon2, Params, Version,
    password_hash::{Error as PasswordError, PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Sqlite, SqliteConnection, SqlitePool};
use subtle::ConstantTimeEq;
use tokio::{sync::Semaphore, task};

use crate::admin::admin_security::{
    AuditAction, AuditActor, AuditOutcome, record_audit, record_audit_details,
};

pub const BOOTSTRAP_LIFETIME_SECONDS: i64 = 15 * 60;
const SESSION_IDLE_SECONDS: i64 = 30 * 60;
const SESSION_ABSOLUTE_SECONDS: i64 = 12 * 60 * 60;
const MAX_PASSWORD_BYTES: usize = 1024;
const PASSWORD_WORKERS: usize = 2;
const TOKEN_BYTES: usize = 32;
const SESSION_DOMAIN: &[u8] = b"shortcircuit/session/v1\0";
const CSRF_DOMAIN: &[u8] = b"shortcircuit/csrf/v1\0";
const KEY_DOMAIN: &[u8] = b"shortcircuit/api-key/v1\0";
/// The lifetime of a new key without an explicit expiry.
pub const KEY_DEFAULT_LIFETIME_SECONDS: i64 = 90 * 24 * 60 * 60;
/// The longest lifetime of a new or rotated key. Keys created before this limit keep their expiry.
pub const KEY_MAX_LIFETIME_SECONDS: i64 = 366 * 24 * 60 * 60;
// The analytics scope grants read-only reports. It does not imply any link permission.
const KEY_SCOPES: [(&str, i64); 4] = [("read", 1), ("write", 2), ("delete", 4), ("analytics", 8)];

// Keep unknown usernames on the same password-verification path as existing accounts.
const DUMMY_PASSWORD_HASH: &str = concat!(
    "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA",
    "$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
);

#[derive(Clone)]
pub struct Auth {
    pool: SqlitePool,
    password_workers: Arc<Semaphore>,
}

#[derive(Clone, Copy)]
pub enum BootstrapKind {
    Setup,
    Recovery,
}

impl BootstrapKind {
    fn name(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Recovery => "recovery",
        }
    }

    fn domain(self) -> &'static [u8] {
        match self {
            Self::Setup => b"shortcircuit/setup/v1\0",
            Self::Recovery => b"shortcircuit/recovery/v1\0",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    Invalid,
    /// A key expiry that is not in the future or exceeds the maximum key lifetime.
    InvalidExpiry,
    /// A key host that is neither in `PUBLIC_HOSTS` nor a managed domain.
    InvalidHost,
    Unauthorized,
    /// The session is valid, but the current password given for a step-up check is wrong.
    IncorrectPassword,
    /// A password change to the password that is already set.
    PasswordUnchanged,
    Conflict,
    Busy,
    NotFound,
    Unavailable,
}

impl fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "invalid authentication input",
            Self::InvalidExpiry => "invalid key expiry",
            Self::InvalidHost => "unknown key host",
            Self::Unauthorized => "invalid or expired credentials",
            Self::IncorrectPassword => "incorrect current password",
            Self::PasswordUnchanged => "the new password equals the current one",
            Self::Conflict => "operation conflicts with the account state",
            Self::Busy => "password verification is busy",
            Self::NotFound => "authentication record not found",
            Self::Unavailable => "authentication service unavailable",
        })
    }
}

impl std::error::Error for AuthError {}

impl From<sqlx::Error> for AuthError {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Serialize)]
pub struct Session {
    pub username: String,
    pub csrf: String,
}

pub struct IssuedSession {
    pub token: String,
    pub session: Session,
}

#[derive(Serialize)]
pub struct KeyMeta {
    pub id: i64,
    pub name: String,
    pub scopes: Vec<String>,
    pub host: Option<String>,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    /// The key is bound to a host that is no longer configured, so every request with it is
    /// refused. Set by the key list.
    pub host_unavailable: bool,
}

pub struct IssuedKey {
    pub key: KeyMeta,
    pub token: String,
}

pub struct KeyAccess {
    pub(crate) id: i64,
    pub host: Option<String>,
    scopes: i64,
}

impl KeyAccess {
    pub fn allows(&self, scope: &str) -> bool {
        scope_bit(scope).is_some_and(|bit| self.scopes & bit != 0)
    }
}

type KeyRow = (i64, String, i64, Option<String>, Option<i64>, i64);
type RotationSource = (String, i64, Option<String>, Option<i64>, i64, bool);

struct VerifiedSession {
    digest: [u8; TOKEN_BYTES],
    password_hash: String,
}

impl From<KeyRow> for KeyMeta {
    fn from((id, name, scopes, host, expires_at, created_at): KeyRow) -> Self {
        Self {
            id,
            name,
            scopes: KEY_SCOPES
                .into_iter()
                .filter(|(_, bit)| scopes & *bit != 0)
                .map(|(name, _)| name.to_owned())
                .collect(),
            host,
            expires_at,
            created_at,
            host_unavailable: false,
        }
    }
}

impl Auth {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            password_workers: Arc::new(Semaphore::new(PASSWORD_WORKERS)),
        }
    }

    pub async fn has_account(&self) -> Result<bool, AuthError> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM admin_accounts WHERE id = 1)")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    pub async fn issue_bootstrap(&self, kind: BootstrapKind) -> Result<String, AuthError> {
        let token = new_token()?;
        let digest = token_hash(kind.domain(), &token);
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "INSERT INTO admin_bootstrap (kind, token_hash, expires_at)
             SELECT ?, ?, unixepoch() + ?
             WHERE EXISTS(SELECT 1 FROM admin_accounts WHERE id = 1) = ?
             ON CONFLICT(kind) DO UPDATE SET
                 token_hash = excluded.token_hash, expires_at = excluded.expires_at",
        )
        .bind(kind.name())
        .bind(digest.as_slice())
        .bind(BOOTSTRAP_LIFETIME_SECONDS)
        .bind(matches!(kind, BootstrapKind::Recovery))
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            return Err(AuthError::Conflict);
        }
        let action = match kind {
            BootstrapKind::Setup => AuditAction::SetupTokenIssued,
            BootstrapKind::Recovery => AuditAction::RecoveryTokenIssued,
        };
        record_audit(
            &mut transaction,
            action,
            AuditActor::System,
            None,
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(token)
    }

    pub async fn setup(
        &self,
        token: &str,
        username: &str,
        password: &str,
    ) -> Result<IssuedSession, AuthError> {
        self.setup_with(token, username, password, false).await
    }

    /// Like `setup`. `restore_discarded` records, in the same transaction, that the caller set a
    /// staged browser restore aside for this reset.
    pub(crate) async fn setup_with(
        &self,
        token: &str,
        username: &str,
        password: &str,
        restore_discarded: bool,
    ) -> Result<IssuedSession, AuthError> {
        let username = valid_label(username).ok_or(AuthError::Invalid)?;
        let kind = BootstrapKind::Setup;
        let digest = self.check_bootstrap(kind, token).await?;
        let hash = self.hash_password(password).await?;
        let mut transaction = self.pool.begin().await?;
        consume_bootstrap(&mut transaction, kind, &digest).await?;
        let result = sqlx::query(
            "INSERT INTO admin_accounts (id, username, password_hash)
             VALUES (1, ?, ?) ON CONFLICT(id) DO NOTHING",
        )
        .bind(username)
        .bind(&hash)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            return Err(AuthError::Conflict);
        }
        let session = insert_session(&mut transaction, &hash).await?;
        if restore_discarded {
            record_restore_discard(&mut transaction, "account_setup").await?;
        }
        record_audit(
            &mut transaction,
            AuditAction::AccountSetup,
            AuditActor::Admin,
            None,
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(session)
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<IssuedSession, AuthError> {
        let username = valid_label(username).ok_or(AuthError::Unauthorized)?;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM admin_accounts WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?;
        let upgraded = self
            .verify_password(
                password,
                stored.as_deref().unwrap_or(DUMMY_PASSWORD_HASH),
                true,
            )
            .await?;
        let mut hash = stored.ok_or(AuthError::Unauthorized)?;
        let mut transaction = self.pool.begin().await?;
        if let Some(upgraded) = upgraded {
            let result = sqlx::query(
                "UPDATE admin_accounts SET password_hash = ? WHERE id = 1 AND password_hash = ?",
            )
            .bind(&upgraded)
            .bind(&hash)
            .execute(&mut *transaction)
            .await?;
            if result.rows_affected() != 1 {
                return Err(AuthError::Unauthorized);
            }
            hash = upgraded;
        }
        let session = insert_session(&mut transaction, &hash).await?;
        sqlx::query(
            "DELETE FROM admin_sessions
             WHERE last_seen_at <= unixepoch() - ? OR created_at <= unixepoch() - ?",
        )
        .bind(SESSION_IDLE_SECONDS)
        .bind(SESSION_ABSOLUTE_SECONDS)
        .execute(&mut *transaction)
        .await?;
        record_audit(
            &mut transaction,
            AuditAction::Login,
            AuditActor::Admin,
            None,
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(session)
    }

    pub async fn recover(&self, token: &str, password: &str) -> Result<IssuedSession, AuthError> {
        self.recover_with(token, password, false).await
    }

    /// Like `recover`, see `setup_with` for `restore_discarded`.
    pub(crate) async fn recover_with(
        &self,
        token: &str,
        password: &str,
        restore_discarded: bool,
    ) -> Result<IssuedSession, AuthError> {
        let kind = BootstrapKind::Recovery;
        let digest = self.check_bootstrap(kind, token).await?;
        let hash = self.hash_password(password).await?;
        let mut transaction = self.pool.begin().await?;
        consume_bootstrap(&mut transaction, kind, &digest).await?;
        let result = sqlx::query("UPDATE admin_accounts SET password_hash = ? WHERE id = 1")
            .bind(&hash)
            .execute(&mut *transaction)
            .await?;
        if result.rows_affected() != 1 {
            return Err(AuthError::Unauthorized);
        }
        let session = replace_sessions(&mut transaction, &hash).await?;
        // Recovery assumes the previous credentials are compromised, including derived keys.
        revoke_all_keys(&mut transaction, "account_recovery").await?;
        if restore_discarded {
            record_restore_discard(&mut transaction, "account_recovery").await?;
        }
        record_audit(
            &mut transaction,
            AuditAction::AccountRecovery,
            AuditActor::Admin,
            None,
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(session)
    }

    pub async fn session(&self, token: &str) -> Result<Session, AuthError> {
        let digest = credential_hash(SESSION_DOMAIN, token)?;
        // Every authenticated browser request touches its session, so a busy database gets a
        // bounded retry instead of failing the request at once. The touch can run again safely.
        let usernames: Vec<String> = crate::store::busy::retry_busy(|| {
            sqlx::query_scalar(
                "UPDATE admin_sessions SET last_seen_at = max(last_seen_at, unixepoch())
                 WHERE token_hash = ? AND last_seen_at > unixepoch() - ?
                     AND created_at > unixepoch() - ?
                 RETURNING (SELECT username FROM admin_accounts WHERE id = account_id)",
            )
            .bind(digest.as_slice())
            .bind(SESSION_IDLE_SECONDS)
            .bind(SESSION_ABSOLUTE_SECONDS)
            .fetch_all(&self.pool)
        })
        .await?;
        let username = usernames
            .into_iter()
            .next()
            .ok_or(AuthError::Unauthorized)?;
        Ok(session_credentials(username, token))
    }

    pub async fn logout(&self, token: &str) -> Result<(), AuthError> {
        let digest = credential_hash(SESSION_DOMAIN, token)?;
        sqlx::query("DELETE FROM admin_sessions WHERE token_hash = ?")
            .bind(digest.as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Changes the password, ends every session, and issues a new one. Every API key is revoked
    /// too unless `keep_keys` is set.
    pub async fn change_password(
        &self,
        token: &str,
        current: &str,
        password: &str,
        keep_keys: bool,
    ) -> Result<IssuedSession, AuthError> {
        self.change_password_with(token, current, password, keep_keys, false)
            .await
    }

    /// Like `change_password`, see `setup_with` for `restore_discarded`.
    pub(crate) async fn change_password_with(
        &self,
        token: &str,
        current: &str,
        password: &str,
        keep_keys: bool,
        restore_discarded: bool,
    ) -> Result<IssuedSession, AuthError> {
        let verified = self.verify_current_session(token, current).await?;
        if bool::from(password.as_bytes().ct_eq(current.as_bytes())) {
            return Err(AuthError::PasswordUnchanged);
        }
        let hash = self.hash_password(password).await?;
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE admin_accounts SET password_hash = ?
             WHERE id = 1 AND password_hash = ? AND EXISTS(
                 SELECT 1 FROM admin_sessions WHERE token_hash = ?
                     AND last_seen_at > unixepoch() - ? AND created_at > unixepoch() - ?
             )",
        )
        .bind(&hash)
        .bind(verified.password_hash)
        .bind(verified.digest.as_slice())
        .bind(SESSION_IDLE_SECONDS)
        .bind(SESSION_ABSOLUTE_SECONDS)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            return Err(AuthError::Unauthorized);
        }
        let session = replace_sessions(&mut transaction, &hash).await?;
        if !keep_keys {
            revoke_all_keys(&mut transaction, "password_change").await?;
        }
        if restore_discarded {
            record_restore_discard(&mut transaction, "password_change").await?;
        }
        record_audit(
            &mut transaction,
            AuditAction::PasswordChange,
            AuditActor::Admin,
            None,
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(session)
    }

    pub(crate) async fn reauthenticate(&self, token: &str, current: &str) -> Result<(), AuthError> {
        let verified = self.verify_current_session(token, current).await?;
        verified.require_current(&self.pool).await
    }

    async fn verify_current_session(
        &self,
        token: &str,
        current: &str,
    ) -> Result<VerifiedSession, AuthError> {
        let digest = credential_hash(SESSION_DOMAIN, token)?;
        let password_hash = session_password_hash(&self.pool, &digest).await?;
        // A wrong password is not an expired session, so clients keep the session.
        self.verify_password(current, &password_hash, false)
            .await
            .map_err(|error| match error {
                AuthError::Unauthorized => AuthError::IncorrectPassword,
                other => other,
            })?;
        Ok(VerifiedSession {
            digest,
            password_hash,
        })
    }

    pub async fn list_keys(&self) -> Result<Vec<KeyMeta>, AuthError> {
        let rows = sqlx::query_as::<_, KeyRow>(
            "SELECT id, name, scopes, host, expires_at, created_at FROM admin_api_keys ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(KeyMeta::from).collect())
    }

    /// Creates a key without a browser session, for tests and local tooling. Browser sessions use
    /// `create_key_for_session`, which requires the current password.
    pub async fn create_key(
        &self,
        name: &str,
        scopes: Vec<String>,
        host: Option<String>,
        expires_at: Option<i64>,
    ) -> Result<IssuedKey, AuthError> {
        let request = KeyRequest::new(name, &scopes, host)?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let issued = request.insert(&mut transaction, expires_at).await?;
        transaction.commit().await?;
        Ok(issued)
    }

    /// Creates a key for a browser session after verifying the current password. The session
    /// must still be current when the key is written, so a concurrent password change, which
    /// revokes keys, cannot be outlived by a key created with the old credentials. A key host
    /// must be in `hosts` or a managed domain when the key is written, so a concurrent domain
    /// deletion cannot leave a key bound to a removed domain.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_key_for_session(
        &self,
        token: &str,
        current: &str,
        name: &str,
        scopes: Vec<String>,
        host: Option<String>,
        expires_at: Option<i64>,
        hosts: &crate::input::PublicHosts,
    ) -> Result<IssuedKey, AuthError> {
        let request = KeyRequest::new(name, &scopes, host)?;
        let verified = self.verify_current_session(token, current).await?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        verified.require_current(&mut *transaction).await?;
        if let Some(host) = &request.host
            && !crate::domains::configured(&mut *transaction, hosts, host).await?
        {
            return Err(AuthError::InvalidHost);
        }
        let issued = request.insert(&mut transaction, expires_at).await?;
        transaction.commit().await?;
        Ok(issued)
    }

    pub async fn rotate_key(
        &self,
        id: i64,
        token: &str,
        current: &str,
    ) -> Result<IssuedKey, AuthError> {
        self.rotate_key_with(id, token, current, None).await
    }

    /// Like `rotate_key`. With `hosts`, a key whose host is not configured is not rotated either,
    /// because the replacement could not be used.
    pub(crate) async fn rotate_key_with(
        &self,
        id: i64,
        token: &str,
        current: &str,
        hosts: Option<&crate::input::PublicHosts>,
    ) -> Result<IssuedKey, AuthError> {
        let verified = self.verify_current_session(token, current).await?;
        let secret = new_token()?;
        let digest = token_hash(KEY_DOMAIN, &secret);
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        verified.require_current(&mut *transaction).await?;
        let (name, scopes, host, expires_at, now, host_removed) =
            sqlx::query_as::<_, RotationSource>(
                "SELECT name, scopes, host, expires_at, unixepoch(), host_removed
                 FROM admin_api_keys WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(AuthError::NotFound)?;
        if expires_at.is_some_and(|expiry| expiry <= now) {
            return Err(AuthError::Conflict);
        }
        // A replacement would start unmarked and revive a key of a deleted domain.
        if host_removed {
            return Err(AuthError::InvalidHost);
        }
        if let (Some(hosts), Some(host)) = (hosts, &host)
            && !crate::domains::configured(&mut *transaction, hosts, host).await?
        {
            return Err(AuthError::InvalidHost);
        }
        // The replacement keeps the expiry within the maximum lifetime, so rotating a key that
        // never expires gives it one.
        let latest = now + KEY_MAX_LIFETIME_SECONDS;
        let expires_at = Some(expires_at.map_or(latest, |expiry| expiry.min(latest)));
        let row = sqlx::query_as::<_, KeyRow>(
            "INSERT INTO admin_api_keys (account_id, token_hash, name, scopes, host, expires_at, created_at)
             VALUES (1, ?, ?, ?, ?, ?, ?)
             RETURNING id, name, scopes, host, expires_at, created_at",
        )
        .bind(digest.as_slice())
        .bind(name)
        .bind(scopes)
        .bind(host)
        .bind(expires_at)
        .bind(now)
        .fetch_one(&mut *transaction)
        .await?;
        sqlx::query("DELETE FROM admin_api_keys WHERE id = ?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        record_audit(
            &mut transaction,
            AuditAction::KeyRotate,
            AuditActor::Admin,
            Some(id),
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(issued_key(row, &secret))
    }

    pub async fn key(&self, token: &str) -> Result<KeyAccess, AuthError> {
        let (id, secret) = token.split_once('.').ok_or(AuthError::Unauthorized)?;
        let id = id
            .parse::<i64>()
            .ok()
            .filter(|value| *value > 0 && value.to_string() == id)
            .ok_or(AuthError::Unauthorized)?;
        let digest = credential_hash(KEY_DOMAIN, secret)?;
        let (stored, scopes, host): (Vec<u8>, i64, Option<String>) = sqlx::query_as(
            "SELECT token_hash, scopes, host FROM admin_api_keys
             WHERE id = ? AND (expires_at IS NULL OR expires_at > unixepoch())
                 AND host_removed = 0",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(AuthError::Unauthorized)?;
        if !bool::from(stored.as_slice().ct_eq(digest.as_slice())) {
            return Err(AuthError::Unauthorized);
        }
        Ok(KeyAccess { id, host, scopes })
    }

    /// The IDs of keys that cannot be used because of their host: marked when an administrator
    /// deleted the domain in the app, or bound to a host that the current configuration does not
    /// list. Only the first is stored; the second clears once the configuration lists the host
    /// again.
    pub async fn keys_with_unavailable_host(
        &self,
        hosts: &crate::input::PublicHosts,
    ) -> Result<Vec<i64>, AuthError> {
        let listed = serde_json::to_string(hosts.all()).map_err(|_| AuthError::Unavailable)?;
        Ok(sqlx::query_scalar(
            "SELECT id FROM admin_api_keys
             WHERE host IS NOT NULL AND (host_removed = 1 OR (
                 host NOT IN (SELECT value FROM json_each(?))
                 AND NOT EXISTS (SELECT 1 FROM domains WHERE domains.host = admin_api_keys.host)
             ))
             ORDER BY id",
        )
        .bind(listed)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn revoke_key(&self, id: i64) -> Result<(), AuthError> {
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query("DELETE FROM admin_api_keys WHERE id = ?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        if result.rows_affected() == 0 {
            return Err(AuthError::NotFound);
        }
        record_audit(
            &mut transaction,
            AuditAction::KeyRevoke,
            AuditActor::Admin,
            Some(id),
            AuditOutcome::Success,
        )
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Whether a setup or recovery token is currently valid, without consuming it.
    pub(crate) async fn bootstrap_valid(&self, kind: BootstrapKind, token: &str) -> bool {
        self.check_bootstrap(kind, token).await.is_ok()
    }

    async fn check_bootstrap(
        &self,
        kind: BootstrapKind,
        token: &str,
    ) -> Result<[u8; TOKEN_BYTES], AuthError> {
        let digest = credential_hash(kind.domain(), token)?;
        let available: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admin_bootstrap
             WHERE kind = ? AND token_hash = ? AND expires_at > unixepoch())",
        )
        .bind(kind.name())
        .bind(digest.as_slice())
        .fetch_one(&self.pool)
        .await?;
        if !available {
            return Err(AuthError::Unauthorized);
        }
        Ok(digest)
    }

    pub(crate) async fn hash_password(&self, password: &str) -> Result<String, AuthError> {
        if password.len() > MAX_PASSWORD_BYTES || password.chars().count() < 12 {
            return Err(AuthError::Invalid);
        }
        let password = password.to_owned();
        self.password_work(move || make_password_hash(&password))
            .await
    }

    pub(crate) async fn verify_password(
        &self,
        password: &str,
        stored: &str,
        upgrade: bool,
    ) -> Result<Option<String>, AuthError> {
        if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
            return Err(AuthError::Unauthorized);
        }
        let password = password.to_owned();
        let stored = stored.to_owned();
        self.password_work(move || {
            let hash = PasswordHash::new(&stored).map_err(|_| AuthError::Unavailable)?;
            let parameters = Params::try_from(&hash).map_err(|_| AuthError::Unavailable)?;
            if !within_cost_ceiling(&parameters) {
                return Err(AuthError::Unavailable);
            }
            let argon2 = Argon2::default();
            argon2
                .verify_password(password.as_bytes(), &hash)
                .map_err(|error| match error {
                    PasswordError::PasswordInvalid => AuthError::Unauthorized,
                    _ => AuthError::Unavailable,
                })?;
            let target = argon2.params();
            let weaker = parameters.m_cost() <= target.m_cost()
                && parameters.t_cost() <= target.t_cost()
                && (parameters.m_cost() < target.m_cost() || parameters.t_cost() < target.t_cost());
            if upgrade && weaker {
                return make_password_hash(&password).map(Some);
            }
            Ok(None)
        })
        .await
    }

    async fn password_work<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, AuthError> + Send + 'static,
    ) -> Result<T, AuthError> {
        let permit = self
            .password_workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| AuthError::Busy)?;
        task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| AuthError::Unavailable)?
    }
}

impl VerifiedSession {
    async fn require_current<'e>(
        &self,
        executor: impl sqlx::Executor<'e, Database = Sqlite>,
    ) -> Result<(), AuthError> {
        let current = session_password_hash(executor, &self.digest).await?;
        if current == self.password_hash {
            Ok(())
        } else {
            Err(AuthError::Unauthorized)
        }
    }
}

async fn session_password_hash<'e>(
    executor: impl sqlx::Executor<'e, Database = Sqlite>,
    digest: &[u8; TOKEN_BYTES],
) -> Result<String, AuthError> {
    sqlx::query_scalar(
        "SELECT account.password_hash FROM admin_accounts AS account
         JOIN admin_sessions AS session ON session.account_id = account.id
         WHERE session.token_hash = ? AND session.last_seen_at > unixepoch() - ?
             AND session.created_at > unixepoch() - ?",
    )
    .bind(digest.as_slice())
    .bind(SESSION_IDLE_SECONDS)
    .bind(SESSION_ABSOLUTE_SECONDS)
    .fetch_optional(executor)
    .await?
    .ok_or(AuthError::Unauthorized)
}

/// A validated key creation request.
struct KeyRequest {
    name: String,
    scopes: i64,
    host: Option<String>,
}

impl KeyRequest {
    fn new(name: &str, scopes: &[String], host: Option<String>) -> Result<Self, AuthError> {
        let name = valid_label(name).ok_or(AuthError::Invalid)?.to_owned();
        let mut bits = 0;
        for scope in scopes {
            bits |= scope_bit(scope).ok_or(AuthError::Invalid)?;
        }
        if bits == 0 {
            return Err(AuthError::Invalid);
        }
        let host = host
            .as_deref()
            .map(|host| crate::input::normalize_host(host).ok_or(AuthError::Invalid))
            .transpose()?;
        Ok(Self {
            name,
            scopes: bits,
            host,
        })
    }

    /// Inserts the key and its audit entry. Without `expires_at` the key expires after the
    /// default lifetime; an explicit expiry must be in the future and within the maximum.
    async fn insert(
        self,
        connection: &mut SqliteConnection,
        expires_at: Option<i64>,
    ) -> Result<IssuedKey, AuthError> {
        let secret = new_token()?;
        let digest = token_hash(KEY_DOMAIN, &secret);
        let row = sqlx::query_as::<_, KeyRow>(
            "INSERT INTO admin_api_keys (account_id, token_hash, name, scopes, host, expires_at, created_at)
             SELECT 1, ?1, ?2, ?3, ?4, coalesce(?5, unixepoch() + ?6), unixepoch()
             WHERE ?5 IS NULL OR (?5 > unixepoch() AND ?5 <= unixepoch() + ?7)
             RETURNING id, name, scopes, host, expires_at, created_at",
        )
        .bind(digest.as_slice())
        .bind(self.name)
        .bind(self.scopes)
        .bind(self.host)
        .bind(expires_at)
        .bind(KEY_DEFAULT_LIFETIME_SECONDS)
        .bind(KEY_MAX_LIFETIME_SECONDS)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(AuthError::InvalidExpiry)?;
        record_audit(
            connection,
            AuditAction::KeyCreate,
            AuditActor::Admin,
            Some(row.0),
            AuditOutcome::Success,
        )
        .await?;
        Ok(issued_key(row, &secret))
    }
}

/// Records that a staged browser restore was discarded for a credential reset.
async fn record_restore_discard(
    connection: &mut SqliteConnection,
    reason: &'static str,
) -> Result<(), AuthError> {
    record_audit_details(
        connection,
        AuditAction::RestoreCancel,
        AuditActor::Admin,
        None,
        AuditOutcome::Success,
        Some(&serde_json::json!({ "reason": reason })),
    )
    .await?;
    Ok(())
}

/// Revokes every API key and records one `key_revoke` entry per key with the reason.
async fn revoke_all_keys(
    connection: &mut SqliteConnection,
    reason: &'static str,
) -> Result<(), AuthError> {
    let revoked: Vec<i64> = sqlx::query_scalar("DELETE FROM admin_api_keys RETURNING id")
        .fetch_all(&mut *connection)
        .await?;
    let details = serde_json::json!({ "reason": reason });
    for id in revoked {
        record_audit_details(
            connection,
            AuditAction::KeyRevoke,
            AuditActor::Admin,
            Some(id),
            AuditOutcome::Success,
            Some(&details),
        )
        .await?;
    }
    Ok(())
}

fn issued_key(row: KeyRow, secret: &str) -> IssuedKey {
    let key = KeyMeta::from(row);
    let token = format!("{}.{secret}", key.id);
    IssuedKey { key, token }
}

async fn consume_bootstrap(
    connection: &mut SqliteConnection,
    kind: BootstrapKind,
    digest: &[u8; TOKEN_BYTES],
) -> Result<(), AuthError> {
    let result = sqlx::query(
        "DELETE FROM admin_bootstrap WHERE kind = ? AND token_hash = ? AND expires_at > unixepoch()",
    )
    .bind(kind.name())
    .bind(digest.as_slice())
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AuthError::Unauthorized);
    }
    Ok(())
}

async fn insert_session(
    connection: &mut SqliteConnection,
    expected_password_hash: &str,
) -> Result<IssuedSession, AuthError> {
    let token = new_token()?;
    let digest = token_hash(SESSION_DOMAIN, &token);
    // A password change can finish while a login is verifying its old hash.
    let usernames = sqlx::query_scalar(
        "INSERT INTO admin_sessions (account_id, token_hash, created_at, last_seen_at)
         SELECT id, ?, unixepoch(), unixepoch() FROM admin_accounts
         WHERE id = 1 AND password_hash = ?
         RETURNING (SELECT username FROM admin_accounts WHERE id = account_id)",
    )
    .bind(digest.as_slice())
    .bind(expected_password_hash)
    .fetch_all(connection)
    .await?;
    let username = usernames
        .into_iter()
        .next()
        .ok_or(AuthError::Unauthorized)?;
    let session = session_credentials(username, &token);
    Ok(IssuedSession { token, session })
}

async fn replace_sessions(
    connection: &mut SqliteConnection,
    password_hash: &str,
) -> Result<IssuedSession, AuthError> {
    sqlx::query("DELETE FROM admin_sessions")
        .execute(&mut *connection)
        .await?;
    sqlx::query("DELETE FROM admin_bootstrap")
        .execute(&mut *connection)
        .await?;
    insert_session(connection, password_hash).await
}

fn session_credentials(username: String, token: &str) -> Session {
    Session {
        username,
        csrf: csrf_token(token),
    }
}

/// The highest Argon2 cost a stored hash may ask for: four times the parameters this release
/// hashes with. Hashes only come from this code, but a restored snapshot can carry any string,
/// and verifying a hash with a huge memory cost would allocate that much per password attempt.
const MAX_HASH_M_COST: u32 = 4 * Params::DEFAULT_M_COST;
const MAX_HASH_T_COST: u32 = 4 * Params::DEFAULT_T_COST;
const MAX_HASH_P_COST: u32 = 4;

fn within_cost_ceiling(parameters: &Params) -> bool {
    parameters.m_cost() <= MAX_HASH_M_COST
        && parameters.t_cost() <= MAX_HASH_T_COST
        && parameters.p_cost() <= MAX_HASH_P_COST
}

/// Whether a stored password hash asks for more Argon2 cost than verification accepts. A string
/// that is not an Argon2 hash is not reported: verification refuses it without any work.
pub(crate) fn excessive_hash_cost(stored: &str) -> bool {
    PasswordHash::new(stored)
        .ok()
        .and_then(|hash| Params::try_from(&hash).ok())
        .is_some_and(|parameters| !within_cost_ceiling(&parameters))
}

/// The CSRF token of a session token.
pub(crate) fn csrf_token(token: &str) -> String {
    lowercase_hex(&token_hash(CSRF_DOMAIN, token))
}

fn make_password_hash(password: &str) -> Result<String, AuthError> {
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|_| AuthError::Unavailable)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::DEFAULT);
    let hash = argon2
        .hash_password_with_salt(password.as_bytes(), &salt)
        .map_err(|_| AuthError::Unavailable)?;
    Ok(hash.to_string())
}

fn valid_label(label: &str) -> Option<&str> {
    let label = label.trim();
    (!label.is_empty() && label.chars().count() <= 64 && !label.chars().any(char::is_control))
        .then_some(label)
}

fn scope_bit(scope: &str) -> Option<i64> {
    KEY_SCOPES
        .into_iter()
        .find_map(|(name, bit)| (name == scope).then_some(bit))
}

fn new_token() -> Result<String, AuthError> {
    let mut bytes = [0; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|_| AuthError::Unavailable)?;
    Ok(lowercase_hex(&bytes))
}

fn credential_hash(domain: &[u8], token: &str) -> Result<[u8; TOKEN_BYTES], AuthError> {
    if token.len() != 2 * TOKEN_BYTES
        || !token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(AuthError::Unauthorized);
    }
    Ok(token_hash(domain, token))
}

fn token_hash(domain: &[u8], token: &str) -> [u8; TOKEN_BYTES] {
    let mut digest = Sha256::new();
    digest.update(domain);
    digest.update(token.as_bytes());
    digest.finalize().into()
}

pub(crate) fn lowercase_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(2 * bytes.len());
    for &byte in bytes {
        token.push(char::from(HEX[usize::from(byte >> 4)]));
        token.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    token
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "synthetic-test-password";
    const NEW_PASSWORD: &str = "synthetic-replacement-password";

    async fn database() -> (tempfile::TempDir, Auth) {
        let directory = tempfile::tempdir().unwrap();
        let pool = crate::open_database(&directory.path().join("test.db"))
            .await
            .unwrap();
        (directory, Auth::new(pool))
    }

    async fn account(auth: &Auth) -> IssuedSession {
        let setup = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
        auth.setup(&setup, "operator", PASSWORD).await.unwrap()
    }

    #[tokio::test]
    async fn simultaneous_setup_claims_can_create_only_one_account() {
        let (_directory, auth) = database().await;
        let token = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
        let (first, second) = tokio::join!(
            auth.setup(&token, "first", PASSWORD),
            auth.setup(&token, "second", PASSWORD),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        assert!(
            matches!(&first, Err(AuthError::Unauthorized))
                || matches!(&second, Err(AuthError::Unauthorized))
        );
        assert!(auth.has_account().await.unwrap());
        assert!(auth.setup(&token, "third", PASSWORD).await.is_err());
        assert!(matches!(
            auth.issue_bootstrap(BootstrapKind::Setup).await,
            Err(AuthError::Conflict)
        ));
        let session = first.ok().or_else(|| second.ok()).unwrap();
        assert!(auth.session(&session.token).await.is_ok());
    }

    #[tokio::test]
    async fn failed_setup_rolls_back_the_account_and_the_claim() {
        let (_directory, auth) = database().await;
        let token = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_session BEFORE INSERT ON admin_sessions
             BEGIN SELECT RAISE(ABORT, 'test session failure'); END",
        )
        .execute(&auth.pool)
        .await
        .unwrap();
        assert!(matches!(
            auth.setup(&token, "operator", PASSWORD).await,
            Err(AuthError::Unavailable)
        ));
        assert!(!auth.has_account().await.unwrap());
        sqlx::query("DROP TRIGGER fail_session")
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(auth.setup(&token, "operator", PASSWORD).await.is_ok());
    }

    #[tokio::test]
    async fn an_expired_claim_cannot_create_an_account() {
        let (_directory, auth) = database().await;
        let token = auth.issue_bootstrap(BootstrapKind::Setup).await.unwrap();
        sqlx::query("UPDATE admin_bootstrap SET expires_at = unixepoch()")
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(matches!(
            auth.setup(&token, "operator", PASSWORD).await,
            Err(AuthError::Unauthorized)
        ));
        assert!(!auth.has_account().await.unwrap());
    }

    #[tokio::test]
    async fn simultaneous_recovery_claims_revoke_old_sessions_once() {
        let (_directory, auth) = database().await;
        let old = account(&auth).await;
        let token = auth.issue_bootstrap(BootstrapKind::Recovery).await.unwrap();
        let (first, second) = tokio::join!(
            auth.recover(&token, NEW_PASSWORD),
            auth.recover(&token, NEW_PASSWORD),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        assert!(
            matches!(&first, Err(AuthError::Unauthorized))
                || matches!(&second, Err(AuthError::Unauthorized))
        );
        let recovered = first.ok().or_else(|| second.ok()).unwrap();
        assert!(auth.session(&old.token).await.is_err());
        assert!(auth.session(&recovered.token).await.is_ok());
        assert!(matches!(
            auth.login("operator", PASSWORD).await,
            Err(AuthError::Unauthorized)
        ));
        assert!(auth.login("operator", NEW_PASSWORD).await.is_ok());
    }

    #[tokio::test]
    async fn password_change_rotates_sessions_and_invalidates_pending_recovery() {
        let (_directory, auth) = database().await;
        let old = account(&auth).await;
        let parallel = auth.login("operator", PASSWORD).await.unwrap();
        let recovery = auth.issue_bootstrap(BootstrapKind::Recovery).await.unwrap();
        assert!(matches!(
            auth.change_password(&old.token, NEW_PASSWORD, PASSWORD, false)
                .await,
            Err(AuthError::IncorrectPassword)
        ));
        assert!(matches!(
            auth.change_password(&old.token, PASSWORD, PASSWORD, false)
                .await,
            Err(AuthError::PasswordUnchanged)
        ));
        let changed = auth
            .change_password(&old.token, PASSWORD, NEW_PASSWORD, false)
            .await
            .unwrap();
        assert!(auth.session(&old.token).await.is_err());
        assert!(auth.session(&parallel.token).await.is_err());
        assert!(auth.recover(&recovery, PASSWORD).await.is_err());
        assert!(auth.session(&changed.token).await.is_ok());
        auth.logout(&changed.token).await.unwrap();
        assert!(auth.session(&changed.token).await.is_err());
    }

    #[tokio::test]
    async fn stored_hashes_above_the_cost_ceiling_are_never_computed() {
        let (_directory, auth) = database().await;
        account(&auth).await;
        // A crafted hash only encodes its parameters; verifying would recompute with them.
        let crafted = |parameters: &str| {
            format!(
                "$argon2id$v=19${parameters}$AAAAAAAAAAAAAAAAAAAAAA\
                 $AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            )
        };
        let hash = crafted("m=4194304,t=2,p=1");
        for over in [
            hash.clone(),
            crafted(&format!("m={},t=2,p=1", MAX_HASH_M_COST + 8)),
            crafted("m=19456,t=9,p=1"),
            crafted("m=19456,t=2,p=5"),
        ] {
            assert!(excessive_hash_cost(&over), "{over}");
        }
        assert!(!excessive_hash_cost(&crafted(&format!(
            "m={MAX_HASH_M_COST},t=8,p=4"
        ))));
        assert!(!excessive_hash_cost(DUMMY_PASSWORD_HASH));
        assert!(!excessive_hash_cost("$argon2id$not-a-hash"));
        let started = std::time::Instant::now();
        assert!(matches!(
            auth.verify_password(PASSWORD, &hash, false).await,
            Err(AuthError::Unavailable)
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        sqlx::query("UPDATE admin_accounts SET password_hash = ?")
            .bind(&hash)
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(auth.login("operator", PASSWORD).await.is_err());
    }

    #[tokio::test]
    async fn successful_login_upgrades_a_weaker_password_hash() {
        let (_directory, auth) = database().await;
        let existing = account(&auth).await;
        let weak = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(1024, 1, 1, None).unwrap(),
        )
        .hash_password_with_salt(PASSWORD.as_bytes(), &[7; 16])
        .unwrap()
        .to_string();
        sqlx::query("UPDATE admin_accounts SET password_hash = ?")
            .bind(&weak)
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(auth.login("operator", PASSWORD).await.is_ok());
        assert!(auth.session(&existing.token).await.is_ok());
        let upgraded: String = sqlx::query_scalar("SELECT password_hash FROM admin_accounts")
            .fetch_one(&auth.pool)
            .await
            .unwrap();
        assert!(upgraded.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert_ne!(weak, upgraded);
    }

    #[tokio::test]
    async fn session_touches_extend_only_the_idle_deadline() {
        let (_directory, auth) = database().await;
        let issued = account(&auth).await;
        let row: (Vec<u8>, i64, i64) = sqlx::query_as(
            "UPDATE admin_sessions SET created_at = unixepoch() - 3600,
             last_seen_at = unixepoch() - 1200
             RETURNING token_hash, created_at, last_seen_at",
        )
        .fetch_one(&auth.pool)
        .await
        .unwrap();
        assert_eq!(issued.token.len(), 64);
        assert_eq!(row.0.len(), 32);
        assert_ne!(issued.token, issued.session.csrf);
        let session = auth.session(&issued.token).await.unwrap();
        assert_eq!(session.csrf, issued.session.csrf);
        let touched: (i64, i64) =
            sqlx::query_as("SELECT created_at, last_seen_at FROM admin_sessions")
                .fetch_one(&auth.pool)
                .await
                .unwrap();
        assert_eq!(touched.0, row.1);
        assert!(touched.1 > row.2);
        sqlx::query("UPDATE admin_sessions SET last_seen_at = unixepoch() - 1800")
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(auth.session(&issued.token).await.is_err());
        let active = auth.login("operator", PASSWORD).await.unwrap();
        sqlx::query("UPDATE admin_sessions SET created_at = unixepoch() - 43200")
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(auth.session(&active.token).await.is_err());
    }

    #[tokio::test]
    async fn a_key_needs_the_password_of_a_session_that_is_still_current() {
        let (_directory, auth) = database().await;
        let old = account(&auth).await;
        let hosts = crate::input::PublicHosts::parse("go.example").unwrap();
        let create = |token: String, current: &'static str| {
            let auth = auth.clone();
            let hosts = hosts.clone();
            async move {
                auth.create_key_for_session(
                    &token,
                    current,
                    "key",
                    vec!["read".into()],
                    None,
                    None,
                    &hosts,
                )
                .await
            }
        };
        // A wrong password leaves the session valid.
        assert!(matches!(
            create(old.token.clone(), NEW_PASSWORD).await,
            Err(AuthError::IncorrectPassword)
        ));
        // The host is checked in the transaction that writes the key.
        let bound = |host: &'static str| {
            let auth = auth.clone();
            let hosts = hosts.clone();
            let token = old.token.clone();
            async move {
                auth.create_key_for_session(
                    &token,
                    PASSWORD,
                    "bound",
                    vec!["read".into()],
                    Some(host.into()),
                    None,
                    &hosts,
                )
                .await
            }
        };
        assert!(matches!(
            bound("gone.example").await,
            Err(AuthError::InvalidHost)
        ));
        sqlx::query("INSERT INTO domains (host, origin) VALUES ('managed.example', 'https://managed.example/')")
            .execute(&auth.pool)
            .await
            .unwrap();
        for host in ["go.example", "managed.example"] {
            let key = bound(host).await.unwrap();
            auth.revoke_key(key.key.id).await.unwrap();
        }
        let kept = create(old.token.clone(), PASSWORD).await.unwrap();
        // A password change ends the session, so its password no longer creates keys, and the
        // key created before is revoked.
        let changed = auth
            .change_password(&old.token, PASSWORD, NEW_PASSWORD, false)
            .await
            .unwrap();
        assert!(matches!(
            create(old.token.clone(), PASSWORD).await,
            Err(AuthError::Unauthorized)
        ));
        assert!(auth.key(&kept.token).await.is_err());
        assert!(create(changed.token, NEW_PASSWORD).await.is_ok());
    }

    #[tokio::test]
    async fn keys_enforce_their_scopes_expiry_and_revocation() {
        let (_directory, auth) = database().await;
        account(&auth).await;
        let issued = auth
            .create_key(
                "reader",
                vec!["read".into()],
                Some("go.example".into()),
                None,
            )
            .await
            .unwrap();
        let listed = auth.list_keys().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, issued.key.id);
        assert_eq!(listed[0].name, "reader");
        let access = auth.key(&issued.token).await.unwrap();
        assert!(access.allows("read"));
        assert!(!access.allows("write"));
        assert_eq!(access.host.as_deref(), Some("go.example"));
        let (id, _) = issued.token.split_once('.').unwrap();
        assert!(auth.key(&format!("{id}.{}", "0".repeat(64))).await.is_err());
        sqlx::query("UPDATE admin_api_keys SET expires_at = unixepoch()")
            .execute(&auth.pool)
            .await
            .unwrap();
        assert!(auth.key(&issued.token).await.is_err());
        let active = auth
            .create_key("writer", vec!["write".into()], None, None)
            .await
            .unwrap();
        assert!(auth.key(&active.token).await.is_ok());
        auth.revoke_key(active.key.id).await.unwrap();
        assert!(auth.key(&active.token).await.is_err());
    }

    #[tokio::test]
    async fn key_rotation_replaces_only_the_selected_active_key() {
        let (_directory, auth) = database().await;
        let session = account(&auth).await;
        let expiry: i64 = sqlx::query_scalar("SELECT unixepoch() + 3600")
            .fetch_one(&auth.pool)
            .await
            .unwrap();
        let old = auth
            .create_key(
                "reader",
                vec!["read".into()],
                Some("go.example".into()),
                Some(expiry),
            )
            .await
            .unwrap();
        assert!(matches!(
            auth.rotate_key(old.key.id, &session.token, NEW_PASSWORD)
                .await,
            Err(AuthError::IncorrectPassword)
        ));
        assert!(auth.key(&old.token).await.is_ok());
        let (first, second) = tokio::join!(
            auth.rotate_key(old.key.id, &session.token, PASSWORD),
            auth.rotate_key(old.key.id, &session.token, PASSWORD),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let rotated = first.ok().or_else(|| second.ok()).unwrap();
        assert_ne!(rotated.key.id, old.key.id);
        assert_eq!(rotated.key.name, old.key.name);
        assert_eq!(rotated.key.scopes, old.key.scopes);
        assert_eq!(rotated.key.host, old.key.host);
        assert_eq!(rotated.key.expires_at, old.key.expires_at);
        assert!(auth.key(&old.token).await.is_err());
        assert!(auth.key(&rotated.token).await.is_ok());
        assert_eq!(auth.list_keys().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn upgrade_keeps_existing_key_grants_and_never_reuses_a_key_id() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keys.db");
        let legacy = crate::store::open_database_at_version(&path, 18).await;
        let legacy_auth = Auth::new(legacy.clone());
        account(&legacy_auth).await;
        let mut issued = Vec::new();
        for (name, scopes) in [
            ("reader", vec!["read".to_owned()]),
            ("all", vec!["read".into(), "write".into(), "delete".into()]),
            ("removed", vec!["delete".to_owned()]),
        ] {
            issued.push(
                legacy_auth
                    .create_key(name, scopes, Some("go.example".into()), None)
                    .await
                    .unwrap(),
            );
        }
        // Schema 18 cannot store the new bit, so the scope is unknown before the upgrade.
        assert!(
            sqlx::query("UPDATE admin_api_keys SET scopes = 8 WHERE name = 'reader'")
                .execute(&legacy)
                .await
                .is_err()
        );
        legacy_auth.revoke_key(issued[2].key.id).await.unwrap();
        legacy.close().await;

        let pool = crate::open_database(&path).await.unwrap();
        let auth = Auth::new(pool);
        for (key, scopes) in [
            (&issued[0], vec!["read"]),
            (&issued[1], vec!["read", "write", "delete"]),
        ] {
            let access = auth.key(&key.token).await.unwrap();
            assert!(!access.allows("analytics"));
            assert_eq!(access.host.as_deref(), Some("go.example"));
            let listed = auth.list_keys().await.unwrap();
            let meta = listed.iter().find(|item| item.id == key.key.id).unwrap();
            assert_eq!(meta.scopes, scopes);
        }
        assert!(auth.key(&issued[2].token).await.is_err());
        let analytics = auth
            .create_key("reports", vec!["analytics".into()], None, None)
            .await
            .unwrap();
        assert!(analytics.key.id > issued[2].key.id);
        let access = auth.key(&analytics.token).await.unwrap();
        assert!(access.allows("analytics"));
        assert!(!access.allows("read"));
        assert_eq!(analytics.key.scopes, ["analytics"]);
        assert!(matches!(
            auth.create_key("unknown", vec!["admin".into()], None, None)
                .await,
            Err(AuthError::Invalid)
        ));
    }

    #[tokio::test]
    async fn rotation_preserves_the_analytics_scope() {
        let (_directory, auth) = database().await;
        let session = account(&auth).await;
        let old = auth
            .create_key(
                "reports",
                vec!["analytics".into(), "read".into()],
                Some("go.example".into()),
                None,
            )
            .await
            .unwrap();
        let rotated = auth
            .rotate_key(old.key.id, &session.token, PASSWORD)
            .await
            .unwrap();
        assert_eq!(rotated.key.scopes, ["read", "analytics"]);
        let access = auth.key(&rotated.token).await.unwrap();
        assert!(access.allows("analytics"));
        assert_eq!(access.host.as_deref(), Some("go.example"));
        assert!(auth.key(&old.token).await.is_err());
    }

    #[tokio::test]
    async fn key_rotation_rolls_back_when_audit_insertion_fails() {
        let (_directory, auth) = database().await;
        let session = account(&auth).await;
        let old = auth
            .create_key("reader", vec!["read".into()], None, None)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_rotation_audit BEFORE INSERT ON admin_audit
             WHEN NEW.action = 'key_rotate' BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
        )
        .execute(&auth.pool)
        .await
        .unwrap();
        assert!(matches!(
            auth.rotate_key(old.key.id, &session.token, PASSWORD).await,
            Err(AuthError::Unavailable)
        ));
        assert!(auth.key(&old.token).await.is_ok());
        assert_eq!(auth.list_keys().await.unwrap().len(), 1);
    }
}
