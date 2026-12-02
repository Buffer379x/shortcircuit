use std::io::Write;

use serde::Serialize;

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RestoreStatus {
    None,
    PendingRestart,
    Applied,
    Failed,
    Interrupted,
    Unavailable,
}

struct RestorePaths {
    pending: PathBuf,
    applying: PathBuf,
    result: PathBuf,
    /// A staged restore set aside during a credential reset. It is never applied.
    held: PathBuf,
}

impl RestorePaths {
    fn new(database: &Path) -> io::Result<Self> {
        Ok(Self {
            pending: sibling(database, ".restore-pending.sqlite")?,
            applying: sibling(database, ".restore-applying.sqlite")?,
            result: sibling(database, ".restore-result")?,
            held: sibling(database, ".restore-held.sqlite")?,
        })
    }

    fn ensure_can_stage(&self) -> io::Result<()> {
        if regular_metadata(&self.pending)?.is_some() || regular_metadata(&self.applying)?.is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a browser restore is already pending",
            ));
        }
        Ok(())
    }

    fn finish(&self, result: &[u8]) -> io::Result<()> {
        let directory = parent(&self.result);
        let temporary = Stage::reserve(directory)?;
        let mut marker = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary.incoming)?;
        marker.write_all(result)?;
        marker.sync_all()?;
        fs::rename(&temporary.incoming, &self.result)?;
        let directory = File::open(directory)?;
        directory.sync_all()?;
        fs::remove_file(&self.applying)?;
        directory.sync_all()
    }
}

pub(crate) struct PendingUpload {
    paths: RestorePaths,
    stage: Stage,
}

impl PendingUpload {
    pub(crate) fn reserve(database: &Path) -> io::Result<Self> {
        let paths = RestorePaths::new(database)?;
        paths.ensure_can_stage()?;
        let stage = Stage::reserve(&fs::canonicalize(parent(database))?)?;
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stage.incoming)?;
        Ok(Self { paths, stage })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.stage.incoming
    }

    pub(crate) async fn validate(self) -> Result<ValidatedUpload, RestoreError> {
        self.validate_with(crate::store::migrator()).await
    }

    async fn validate_with(self, migrator: &Migrator) -> Result<ValidatedUpload, RestoreError> {
        let mut incoming = open_regular(self.path())?;
        let metadata = incoming.metadata()?;
        check_snapshot_header(&mut incoming, &metadata)?;
        drop(incoming);
        let mut schemas = Schemas::new(&self.stage.directory, migrator).await?;
        // Check a private copy: the checks open it read-write, and the upload itself stays
        // byte-identical, at its own schema, until startup activates it. Startup repeats the
        // checks and the upgrade on its own staged copy.
        let source = self.path().to_owned();
        let trial = self.stage.directory.join("validation.sqlite");
        let copy = trial.clone();
        tokio::task::spawn_blocking(move || {
            let mut source = open_regular(&source)?;
            let metadata = source.metadata()?;
            copy_private(&mut source, &metadata, &copy)
        })
        .await??;
        let checked = async {
            let (schema_version, created_at) = validate_snapshot(&trial, &mut schemas).await?;
            if schema_version < schemas.current_version() {
                // Prove the upgrade on the same private copy.
                upgrade_snapshot(&trial, schema_version, &schemas).await?;
            }
            // Refuse row content that the restart would refuse, before anything is staged.
            check_content(&trial).await?;
            Ok::<_, RestoreError>((schema_version, created_at))
        }
        .await;
        let _ = fs::remove_file(&trial);
        let (schema_version, created_at) = checked?;
        let target_schema_version = schemas.current_version();
        Ok(ValidatedUpload {
            pending: self,
            schema_version,
            target_schema_version,
            created_at,
        })
    }
}

pub(crate) struct ValidatedUpload {
    pending: PendingUpload,
    /// Schema of the uploaded snapshot.
    pub(crate) schema_version: i64,
    /// Schema the snapshot will have after the restart that applies it.
    pub(crate) target_schema_version: i64,
    pub(crate) created_at: i64,
}

impl ValidatedUpload {
    pub(crate) fn publish(self) -> io::Result<()> {
        let pending = &self.pending;
        pending.paths.ensure_can_stage()?;
        let directory = File::open(parent(&pending.paths.pending))?;
        File::open(pending.path())?.sync_all()?;
        fs::hard_link(pending.path(), &pending.paths.pending)?;
        if let Err(error) = directory.sync_all() {
            let _ = fs::remove_file(&pending.paths.pending);
            let _ = directory.sync_all();
            return Err(error);
        }
        Ok(())
    }
}

pub(crate) fn has_pending_work(database: &Path) -> io::Result<bool> {
    let paths = RestorePaths::new(database)?;
    Ok(regular_metadata(&paths.pending)?.is_some() || regular_metadata(&paths.applying)?.is_some())
}

pub(crate) fn cancel_pending_restore(database: &Path) -> io::Result<()> {
    let paths = RestorePaths::new(database)?;
    if regular_metadata(&paths.pending)?.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "there is no pending browser restore",
        ));
    }
    let directory = File::open(parent(&paths.pending))?;
    fs::remove_file(&paths.pending)?;
    directory.sync_all()
}

/// A staged restore set aside while the credentials are reset. Setting it aside before the reset
/// commits means a crash at any point can never activate it with the earlier credentials: a held
/// file is discarded at the next start.
pub(crate) struct HeldRestore {
    paths: RestorePaths,
}

/// Sets a staged browser restore aside, or returns `None` when none is staged.
pub(crate) fn hold_pending_restore(database: &Path) -> io::Result<Option<HeldRestore>> {
    let paths = RestorePaths::new(database)?;
    if regular_metadata(&paths.pending)?.is_none() {
        return Ok(None);
    }
    let directory = File::open(parent(&paths.pending))?;
    fs::rename(&paths.pending, &paths.held)?;
    directory.sync_all()?;
    Ok(Some(HeldRestore { paths }))
}

impl HeldRestore {
    /// Discards the restore after the reset committed.
    pub(crate) fn discard(self) -> io::Result<()> {
        let directory = File::open(parent(&self.paths.held))?;
        fs::remove_file(&self.paths.held)?;
        directory.sync_all()
    }

    /// Stages the restore again after the reset failed. If another restore was staged in the
    /// meantime, that one stays and this one is discarded.
    pub(crate) fn restage(self) -> io::Result<()> {
        let directory = File::open(parent(&self.paths.held))?;
        if self.paths.ensure_can_stage().is_ok() {
            fs::hard_link(&self.paths.held, &self.paths.pending)?;
        }
        fs::remove_file(&self.paths.held)?;
        directory.sync_all()
    }
}

/// Removes a restore that a credential reset set aside but could not finish discarding.
fn discard_held(database: &Path) -> io::Result<()> {
    let paths = RestorePaths::new(database)?;
    if regular_metadata(&paths.held)?.is_some() {
        let directory = File::open(parent(&paths.held))?;
        fs::remove_file(&paths.held)?;
        directory.sync_all()?;
        tracing::info!("discarded a browser restore that was set aside by a credential reset");
    }
    Ok(())
}

pub(crate) fn restore_status(database: &Path) -> RestoreStatus {
    read_status(database).unwrap_or(RestoreStatus::Unavailable)
}

fn read_status(database: &Path) -> io::Result<RestoreStatus> {
    let paths = RestorePaths::new(database)?;
    if regular_metadata(&paths.applying)?.is_some() {
        return Ok(RestoreStatus::Interrupted);
    }
    if regular_metadata(&paths.pending)?.is_some() {
        return Ok(RestoreStatus::PendingRestart);
    }
    if regular_metadata(&paths.result)?.is_none() {
        return Ok(RestoreStatus::None);
    }
    let mut result = Vec::with_capacity(16);
    open_regular(&paths.result)?
        .take(16)
        .read_to_end(&mut result)?;
    Ok(match result.as_slice() {
        b"applied\n" => RestoreStatus::Applied,
        b"failed\n" => RestoreStatus::Failed,
        b"interrupted\n" => RestoreStatus::Interrupted,
        _ => RestoreStatus::Unavailable,
    })
}

/// Take the server's shared lock after processing a staged activation offline. When no other
/// process uses the data directory, first remove staging directories that interrupted work
/// left behind.
pub async fn apply_pending_restore(database: &Path) -> io::Result<(File, Option<bool>)> {
    match data_lock(database, true) {
        Ok(_exclusive) => {
            remove_stale_staging(database);
        }
        // Another process, such as a running backup, may still use its staging directory.
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error),
    }
    let shared = data_lock(database, false)?;
    if discard_held(database).is_err() {
        tracing::warn!("could not remove a browser restore set aside by a credential reset");
    }
    match has_pending_work(database) {
        Ok(true) => {}
        Ok(false) => return Ok((shared, None)),
        Err(error) => {
            tracing::warn!(
                reason_code = io_code(&error),
                "could not inspect pending browser restore"
            );
            return Ok((shared, None));
        }
    }

    drop(shared);
    let outcome = match data_lock(database, true) {
        Ok(exclusive) => {
            match apply_offline(database, Arc::new(exclusive), crate::store::migrator()).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(
                        reason_code = io_code(&error),
                        "could not finish pending browser restore"
                    );
                    Some(false)
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
        Err(error) => return Err(error),
    };
    Ok((data_lock(database, false)?, outcome))
}

async fn apply_offline(
    database: &Path,
    lock: Arc<File>,
    migrator: &Migrator,
) -> io::Result<Option<bool>> {
    let paths = RestorePaths::new(database)?;
    if regular_metadata(&paths.applying)?.is_some() {
        tracing::warn!(
            reason_code = "interrupted",
            "pending browser restore was interrupted"
        );
        paths.finish(b"interrupted\n")?;
        return Ok(Some(false));
    }
    if regular_metadata(&paths.pending)?.is_none() {
        return Ok(None);
    }

    // Claim durably before touching the database. A crash cannot replay this restore.
    let directory = File::open(parent(&paths.pending))?;
    fs::rename(&paths.pending, &paths.applying)?;
    directory.sync_all()?;
    // Keep the exclusive lock through result publication as well as activation.
    let (applied, reporter): (bool, &[u8]) =
        match restore_with(database, &paths.applying, Arc::clone(&lock), migrator).await {
            Ok(outcome) => {
                tracing::info!(
                    schema = outcome.schema_version,
                    upgraded_to = outcome.upgraded_to,
                    "pending browser restore applied"
                );
                (true, b"applied\n")
            }
            Err(error) => {
                // Reason codes and schema refusals carry no paths or data, so they can be logged.
                let code = reason_code(error.as_ref());
                match error.downcast_ref::<SchemaRefusal>() {
                    Some(refusal) => {
                        tracing::warn!(
                            reason_code = code,
                            reason = %refusal,
                            "pending browser restore failed"
                        );
                    }
                    None => tracing::warn!(reason_code = code, "pending browser restore failed"),
                }
                (false, b"failed\n")
            }
        };
    if paths.finish(reporter).is_err() {
        tracing::warn!("could not persist pending browser restore result");
    }
    Ok(Some(applied))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn database(path: &Path, slug: &str) -> sqlx::SqlitePool {
        let pool = crate::open_database(path).await.unwrap();
        sqlx::query(
            "INSERT INTO links (host, slug, target) VALUES ('go.example', ?, 'https://target.example')",
        )
        .bind(slug)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn slug(path: &Path) -> String {
        let pool = crate::open_database(path).await.unwrap();
        let result = sqlx::query_scalar("SELECT slug FROM links")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        result
    }

    #[tokio::test]
    async fn startup_removes_interrupted_staging_only_while_no_process_uses_the_data() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("live.sqlite");
        database(&live, "kept").await.close().await;
        let backups = work.path().join("backups");
        let nonce = "0123456789abcdef0123456789abcdef";
        let staged = [
            work.path().join(format!(".restore-{nonce}")),
            backups.join(format!(".snapshot-{nonce}")),
            backups.join("scheduled").join(format!(".snapshot-{nonce}")),
            backups
                .join("pre-upgrade")
                .join(format!(".snapshot-{nonce}")),
        ];
        for directory in &staged {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join("incoming.sqlite"), b"synthetic copy").unwrap();
        }
        fs::hard_link(&live, staged[0].join("previous.sqlite")).unwrap();
        // Names this code never stages, a link to a directory elsewhere, and files stay.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), b"outside").unwrap();
        let link = work
            .path()
            .join(".restore-fedcba9876543210fedcba9876543210");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let kept = [
            work.path().join(".restore-notes"),
            work.path().join(".restore-0123"),
            backups.join(".snapshot-0123456789ABCDEF0123456789ABCDEF"),
            backups.join(format!("shortcircuit-1-{nonce}.sqlite")),
        ];
        fs::write(&kept[0], b"synthetic").unwrap();
        fs::create_dir_all(&kept[1]).unwrap();
        fs::create_dir_all(&kept[2]).unwrap();
        fs::write(&kept[3], b"synthetic").unwrap();

        // A process that holds the shared lock may still be writing into its directory.
        let running = data_lock(&live, false).unwrap();
        let (shared, _) = apply_pending_restore(&live).await.unwrap();
        drop(shared);
        assert!(staged.iter().all(|directory| directory.exists()));
        drop(running);

        let (shared, _) = apply_pending_restore(&live).await.unwrap();
        drop(shared);
        for directory in &staged {
            assert!(!directory.exists(), "{}", directory.display());
        }
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside.path().join("keep").exists());
        for path in &kept {
            assert!(path.exists(), "{}", path.display());
        }
        assert_eq!(slug(&live).await, "kept");
    }

    #[tokio::test]
    async fn a_pending_snapshot_activates_only_once_while_offline() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("live.sqlite");
        let lock = data_lock(&live, false).unwrap();
        database(&live, "original").await.close().await;
        let source = database(&work.path().join("source.sqlite"), "candidate").await;
        let snapshot = crate::backup::create_snapshot(&source, &work.path().join("backups"))
            .await
            .unwrap();
        source.close().await;
        let pending = PendingUpload::reserve(&live).unwrap();
        fs::copy(snapshot, pending.path()).unwrap();
        pending.validate().await.unwrap().publish().unwrap();

        assert_eq!(
            PendingUpload::reserve(&live).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );

        assert_eq!(restore_status(&live), RestoreStatus::PendingRestart);
        let (shared, outcome) = apply_pending_restore(&live).await.unwrap();
        assert_eq!(outcome, None);
        drop(shared);
        assert_eq!(slug(&live).await, "original");
        drop(lock);

        let (shared, outcome) = apply_pending_restore(&live).await.unwrap();
        assert_eq!(outcome, Some(true));
        drop(shared);
        assert_eq!(restore_status(&live), RestoreStatus::Applied);
        assert_eq!(slug(&live).await, "candidate");
        let (shared, outcome) = apply_pending_restore(&live).await.unwrap();
        assert_eq!(outcome, None);
        drop(shared);
        assert_eq!(restore_status(&live), RestoreStatus::Applied);
        let rollbacks = fs::read_dir(work.path()).unwrap().filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".rollback-")
        });
        assert_eq!(rollbacks.count(), 1);
    }

    #[tokio::test]
    async fn an_older_upload_is_staged_unchanged_and_upgraded_on_restart() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("data").join("live.sqlite");
        database(&live, "original").await.close().await;
        let snapshot = super::super::tests::snapshot_at(work.path(), 11, "candidate").await;
        let pending = PendingUpload::reserve(&live).unwrap();
        fs::copy(&snapshot, pending.path()).unwrap();
        let validated = pending.validate().await.unwrap();
        let current = super::super::tests::current_version();
        assert_eq!(
            (validated.schema_version, validated.target_schema_version),
            (11, current)
        );
        validated.publish().unwrap();
        // Validation proves the upgrade on a copy; the staged file keeps its own schema.
        let paths = RestorePaths::new(&live).unwrap();
        assert_eq!(
            fs::read(&paths.pending).unwrap(),
            fs::read(&snapshot).unwrap()
        );

        let (shared, outcome) = apply_pending_restore(&live).await.unwrap();
        assert_eq!(outcome, Some(true));
        drop(shared);
        assert_eq!(restore_status(&live), RestoreStatus::Applied);
        let pool = crate::open_database(&live).await.unwrap();
        let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(version, current);
        assert_eq!(slug(&live).await, "candidate");
        assert!(!live.with_file_name("backups").exists());
    }

    #[tokio::test]
    async fn a_failing_upgrade_is_refused_at_upload_and_fails_safe_on_restart() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("data").join("live.sqlite");
        database(&live, "original").await.close().await;
        let original = fs::read(&live).unwrap();
        let snapshot = super::super::tests::snapshot_at(
            work.path(),
            super::super::tests::current_version(),
            "candidate",
        )
        .await;
        let migrator = super::super::tests::failing_upgrade();

        let pending = PendingUpload::reserve(&live).unwrap();
        fs::copy(&snapshot, pending.path()).unwrap();
        let error = pending.validate_with(&migrator).await.err().unwrap();
        assert!(matches!(
            error.downcast_ref::<SchemaRefusal>(),
            Some(SchemaRefusal::UpgradeFailed { .. })
        ));
        assert_eq!(restore_status(&live), RestoreStatus::None);

        // A snapshot staged by a release that could upgrade it still fails safe at startup.
        let pending = PendingUpload::reserve(&live).unwrap();
        fs::copy(&snapshot, pending.path()).unwrap();
        pending.validate().await.unwrap().publish().unwrap();
        let lock = Arc::new(data_lock(&live, true).unwrap());
        assert_eq!(
            apply_offline(&live, lock, &migrator).await.unwrap(),
            Some(false)
        );
        assert_eq!(restore_status(&live), RestoreStatus::Failed);
        assert_eq!(fs::read(&live).unwrap(), original);
        let leftovers = fs::read_dir(live.parent().unwrap())
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                let name = name.to_string_lossy();
                name.contains(".rollback-") || name.starts_with(".restore-")
            });
        assert_eq!(leftovers.count(), 0);
        assert_eq!(slug(&live).await, "original");
    }

    #[tokio::test]
    async fn an_invalid_upload_cannot_be_armed() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("live.sqlite");
        database(&live, "original").await.close().await;
        let pending = PendingUpload::reserve(&live).unwrap();
        fs::write(pending.path(), b"invalid snapshot").unwrap();
        let temporary = pending.path().to_owned();

        assert!(pending.validate().await.is_err());
        assert!(!temporary.exists());
        assert_eq!(restore_status(&live), RestoreStatus::None);
        assert_eq!(slug(&live).await, "original");
    }

    #[tokio::test]
    async fn a_failed_activation_is_consumed_and_keeps_the_previous_database() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("live.sqlite");
        database(&live, "original").await.close().await;
        let paths = RestorePaths::new(&live).unwrap();
        fs::write(&paths.pending, b"invalid snapshot").unwrap();

        drop(apply_pending_restore(&live).await.unwrap());
        assert_eq!(restore_status(&live), RestoreStatus::Failed);
        assert!(!paths.pending.exists());
        assert!(!paths.applying.exists());
        drop(apply_pending_restore(&live).await.unwrap());
        assert_eq!(slug(&live).await, "original");
    }

    #[tokio::test]
    async fn an_interrupted_attempt_does_not_automatically_retry() {
        let work = tempfile::tempdir().unwrap();
        let live = work.path().join("live.sqlite");
        database(&live, "original").await.close().await;
        let paths = RestorePaths::new(&live).unwrap();
        fs::write(&paths.applying, b"previous attempt").unwrap();

        drop(apply_pending_restore(&live).await.unwrap());
        assert_eq!(restore_status(&live), RestoreStatus::Interrupted);
        assert!(!paths.applying.exists());
        assert_eq!(slug(&live).await, "original");
    }
}
