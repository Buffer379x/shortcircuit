//! Row content checks for a snapshot at the current schema.
//!
//! The schema and SQLite checks prove that a snapshot is a well-formed ShortCircuit database, but
//! its rows could still hold values that no write path accepts, for example a destination with a
//! `javascript:` scheme, a domain origin on another host, or a stored password hash that asks for
//! gigabytes of memory per verification. These checks apply the same rules as live writes to
//! every value that the public listener sends as `Location`, that the interface binds to a link,
//! that it serves in bulk, or that it verifies, and refuse the snapshot with a fixed reason code
//! instead of rewriting anything. Every release wrote these values through the same rules, so
//! backups that ShortCircuit made pass.

use futures_util::TryStreamExt;
use sqlx::SqliteConnection;

use super::{Refusal, RestoreError, refusal};
use crate::{
    auth::excessive_hash_cost,
    domains::canonical_origin,
    input::{normalize_host, valid_target},
};

/// More than any redirect policy or history entry that a write can produce (16 rules with
/// 4,096-byte destinations and 8 conditions each stay below 300 KiB).
pub(super) const MAX_STORED_JSON_BYTES: i64 = 1024 * 1024;

pub(super) const INVALID_DESTINATION: Refusal = refusal(
    "invalid_destination",
    "snapshot contains a link host, destination, rule destination, or domain fallback that \
     ShortCircuit would not accept",
);
pub(super) const INVALID_ORIGIN: Refusal = refusal(
    "invalid_origin",
    "snapshot contains a domain whose host or origin ShortCircuit would not accept",
);
pub(super) const OVERSIZED_CONTENT: Refusal = refusal(
    "oversized_content",
    "snapshot contains a redirect policy or history entry larger than any write produces",
);
pub(super) const PASSWORD_COST: Refusal = refusal(
    "password_cost",
    "snapshot contains a password hash with a higher cost than ShortCircuit verifies",
);

/// The content refusals, which the upload reports with their own problem code.
pub(super) const REFUSALS: [Refusal; 4] = [
    INVALID_DESTINATION,
    INVALID_ORIGIN,
    OVERSIZED_CONTENT,
    PASSWORD_COST,
];

fn normalized(host: &str) -> bool {
    normalize_host(host).as_deref() == Some(host)
}

/// Checks every link, policy, domain, history entry, and stored password hash. Rows are read
/// one at a time, so memory stays bounded for large snapshots.
pub(super) async fn check(connection: &mut SqliteConnection) -> Result<(), RestoreError> {
    let mut links = sqlx::query_as::<_, (String, String)>("SELECT host, target FROM links")
        .fetch(&mut *connection);
    while let Some((host, target)) = links.try_next().await? {
        if !normalized(&host) || !valid_target(&target) {
            return Err(INVALID_DESTINATION.into());
        }
    }
    drop(links);

    let oversized: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM link_redirect_policies WHERE length(CAST(rules AS BLOB)) > ?1)
             OR EXISTS(SELECT 1 FROM link_history WHERE length(CAST(previous AS BLOB)) > ?1)",
    )
    .bind(MAX_STORED_JSON_BYTES)
    .fetch_one(&mut *connection)
    .await?;
    if oversized {
        return Err(OVERSIZED_CONTENT.into());
    }

    // Rule destinations are redirect targets like the link's own. The schema already requires
    // a JSON array; each rule's `target` must pass the same check as on a policy write.
    let mut rules = sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(CAST(json_extract(rule.value, '$.target') AS TEXT), '')
         FROM link_redirect_policies AS policy, json_each(policy.rules) AS rule",
    )
    .fetch(&mut *connection);
    while let Some(target) = rules.try_next().await? {
        if !valid_target(&target) {
            return Err(INVALID_DESTINATION.into());
        }
    }
    drop(rules);

    let mut domains = sqlx::query_as::<_, (String, String, Option<String>, Option<String>)>(
        "SELECT host, origin, root_target, missing_target FROM domains",
    )
    .fetch(&mut *connection);
    while let Some((host, origin, root, missing)) = domains.try_next().await? {
        if !normalized(&host) || canonical_origin(&host, &origin).as_deref() != Some(&origin) {
            return Err(INVALID_ORIGIN.into());
        }
        if [root, missing]
            .iter()
            .flatten()
            .any(|target| !valid_target(target))
        {
            return Err(INVALID_DESTINATION.into());
        }
    }
    drop(domains);

    let mut hashes = sqlx::query_scalar::<_, String>(
        "SELECT password_hash FROM admin_accounts
         UNION ALL SELECT password_hash FROM link_protection WHERE password_hash IS NOT NULL",
    )
    .fetch(&mut *connection);
    while let Some(hash) = hashes.try_next().await? {
        if excessive_hash_cost(&hash) {
            return Err(PASSWORD_COST.into());
        }
    }
    Ok(())
}
