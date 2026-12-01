use std::{
    error::Error,
    fmt,
    fs::{self, DirBuilder, File, Metadata, TryLockError},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use sqlx::{
    Connection, SqliteConnection, SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

use crate::backup::MAX_SNAPSHOT_BYTES;
mod content;
mod pending;

pub use pending::apply_pending_restore;
pub(crate) use pending::{
    HeldRestore, PendingUpload, RestoreStatus, cancel_pending_restore, hold_pending_restore,
    restore_status,
};
const MARKER_NAME: &str = "shortcircuit_backup_metadata";
const MARKER_SQL: &str = "CREATE TABLE shortcircuit_backup_metadata (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    format_version INTEGER NOT NULL CHECK (format_version > 0),
    schema_version INTEGER NOT NULL CHECK (schema_version > 0),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
) STRICT";
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Oldest snapshot schema this release restores and upgrades. 0.6.0-preview.1 wrote the first
/// verified snapshots, at schema 6, in the format still used, and its migrations are unchanged.
pub(crate) const MIN_RESTORE_SCHEMA: i64 = 6;

/// SQLite work on one snapshot file in one restore step, such as validation, the upgrade, or
/// the scrub, may take this long plus `BUDGET_PER_GIB` for each GiB of the file. The work stops
/// when the budget expires, and also when the step is abandoned, for example because the
/// upload request ended.
const BUDGET_BASE: Duration = Duration::from_secs(120);
const BUDGET_PER_GIB: Duration = Duration::from_secs(300);
/// SQLite virtual machine steps between two budget checks.
const BUDGET_STEPS: i32 = 1000;
/// More schema objects than any supported schema defines.
const MAX_SCHEMA_OBJECTS: i64 = 4096;
const MIGRATIONS_TABLE: &str = "_sqlx_migrations";

type RestoreError = Box<dyn Error + Send + Sync>;
type SchemaRow = (String, String, String, Option<String>);
type MigrationRow = (i64, String, i64, Vec<u8>);

#[derive(Debug)]
pub struct RestoreOutcome {
    pub rollback: Option<PathBuf>,
    pub rollback_is_snapshot: bool,
    /// Schema of the snapshot as it was created.
    pub schema_version: i64,
    /// Schema the restored database was upgraded to, when the snapshot was older.
    pub upgraded_to: Option<i64>,
    pub created_at: i64,
}

/// Why this release cannot restore a snapshot's schema.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum SchemaRefusal {
    /// A later release created the snapshot.
    Newer { found: i64, current: i64 },
    /// The snapshot predates the oldest supported schema.
    Older { found: i64, current: i64 },
    /// Versions, descriptions, results, or checksums differ from the embedded migrations.
    Mismatch,
    /// Applying the remaining migrations to a copy of the snapshot failed.
    UpgradeFailed { found: i64, current: i64 },
}

impl fmt::Display for SchemaRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Newer { found, current } => write!(
                formatter,
                "snapshot uses schema {found}, but this ShortCircuit version supports schemas up to \
                 {current}. Restore it with the release that created it or a later one"
            ),
            Self::Older { found, current } => write!(
                formatter,
                "snapshot uses schema {found}, but this ShortCircuit version restores schemas \
                 {MIN_RESTORE_SCHEMA} to {current}. Restore it with the release that created it, \
                 then upgrade"
            ),
            Self::Mismatch => formatter.write_str(
                "snapshot migration versions, descriptions, or checksums do not match this \
                 ShortCircuit version",
            ),
            Self::UpgradeFailed { found, current } => write!(
                formatter,
                "snapshot uses schema {found} and could not be upgraded to schema {current}. \
                 Check free space on the data volume, or restore it with the release that \
                 created it, then upgrade"
            ),
        }
    }
}

impl Error for SchemaRefusal {}

impl SchemaRefusal {
    fn code(self) -> &'static str {
        match self {
            Self::Newer { .. } => "schema_newer",
            Self::Older { .. } => "schema_older",
            Self::Mismatch => "migrations_mismatch",
            Self::UpgradeFailed { .. } => "upgrade_failed",
        }
    }
}

/// A snapshot that validation refused. The code is fixed and carries no data, so it can be
/// logged.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct Refusal {
    code: &'static str,
    message: &'static str,
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for Refusal {}

const fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal { code, message }
}

const UNSUPPORTED_OBJECTS: Refusal = refusal(
    "unsupported_objects",
    "snapshot contains views, virtual tables, statistics tables, or other schema objects that \
     ShortCircuit does not create",
);
const MIGRATION_TABLE: Refusal = refusal(
    "migration_table",
    "snapshot migration history is not the table ShortCircuit creates",
);
const NO_MIGRATION_HISTORY: Refusal = refusal(
    "no_migration_history",
    "snapshot has no readable migration history",
);
const SCHEMA_MISMATCH: Refusal = refusal(
    "schema_mismatch",
    "snapshot schema does not match this ShortCircuit version",
);
const FORMAT_MARKER: Refusal = refusal(
    "format_marker",
    "snapshot format marker is missing or invalid",
);
const METADATA: Refusal = refusal(
    "metadata",
    "snapshot metadata does not describe a supported format for this schema",
);
const INTEGRITY: Refusal = refusal("integrity", "snapshot failed the SQLite integrity check");
const FOREIGN_KEYS: Refusal = refusal(
    "foreign_keys",
    "snapshot failed the SQLite foreign-key check",
);
const TIME_LIMIT: Refusal = refusal("time_limit", "snapshot processing exceeded its time limit");
const STOPPED: Refusal = refusal("stopped", "snapshot processing was stopped");

/// A fixed, data-free code for why a restore failed, for logs.
pub(crate) fn reason_code(error: &(dyn Error + Send + Sync + 'static)) -> &'static str {
    if let Some(refusal) = error.downcast_ref::<Refusal>() {
        return refusal.code;
    }
    if let Some(refusal) = error.downcast_ref::<SchemaRefusal>() {
        return refusal.code();
    }
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return io_code(error);
    }
    if error.downcast_ref::<sqlx::Error>().is_some() {
        return "database";
    }
    "internal"
}

fn io_code(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::InvalidData => "invalid_file",
        io::ErrorKind::InvalidInput => "invalid_input",
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::WouldBlock => "busy",
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::PermissionDenied => "permission_denied",
        _ => "io",
    }
}

/// A wall-clock budget for SQLite work on an untrusted snapshot file. Connections opened
/// through it interrupt their statement once the deadline passes or the budget is dropped.
struct Budget {
    state: Arc<BudgetState>,
}

struct BudgetState {
    deadline: Instant,
    dropped: AtomicBool,
}

impl BudgetState {
    fn proceed(&self) -> bool {
        !self.dropped.load(Ordering::Relaxed) && Instant::now() < self.deadline
    }
}

impl Budget {
    fn new(limit: Duration) -> Self {
        Self {
            state: Arc::new(BudgetState {
                deadline: Instant::now() + limit,
                dropped: AtomicBool::new(false),
            }),
        }
    }

    /// The budget for one step on `path`, scaled by the file size.
    fn for_file(path: &Path) -> io::Result<Self> {
        let gib = fs::metadata(path)?.len() as f64 / f64::from(1_u32 << 30);
        Ok(Self::new(BUDGET_BASE + BUDGET_PER_GIB.mul_f64(gib)))
    }

    async fn connect(
        &self,
        options: &SqliteConnectOptions,
    ) -> Result<SqliteConnection, RestoreError> {
        let mut connection = SqliteConnection::connect_with(options).await?;
        let state = Arc::clone(&self.state);
        connection
            .lock_handle()
            .await?
            .set_progress_handler(BUDGET_STEPS, move || state.proceed());
        Ok(connection)
    }

    /// Reports an error of work under this budget as a time limit once the budget has ended.
    fn explain(&self, error: RestoreError) -> RestoreError {
        if self.state.dropped.load(Ordering::Relaxed) {
            STOPPED.into()
        } else if Instant::now() >= self.state.deadline {
            TIME_LIMIT.into()
        } else {
            error
        }
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        self.state.dropped.store(true, Ordering::Relaxed);
    }
}

/// Hold this file for as long as the process uses the database.
pub fn data_lock(database: &Path, exclusive: bool) -> io::Result<File> {
    let path = sibling(database, ".lock")?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent(&path))?;
    crate::store::prepare_temp_directory()?;
    regular_metadata(&path)?;

    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    let metadata = checked_metadata(&lock, &path)?;
    if metadata.nlink() != 1 || metadata.permissions().mode() & 0o777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "database lock must be a private file with mode 0600",
        ));
    }

    let result = if exclusive {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    };
    result.map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "database is in use by another ShortCircuit process",
        ),
        TryLockError::Error(error) => error,
    })?;
    checked_metadata(&lock, &path)?;
    Ok(lock)
}

/// Where interrupted work can leave private staging directories: `.restore-<nonce>` beside the
/// database from uploads and restores, and `.snapshot-<nonce>` in the backup directories from
/// backups, downloads, and status updates.
fn staging_locations(database: &Path) -> [(PathBuf, &'static str); 4] {
    let backups = database.with_file_name("backups");
    [
        (parent(database).to_owned(), ".restore-"),
        (backups.join("scheduled"), ".snapshot-"),
        (backups.join("pre-upgrade"), ".snapshot-"),
        (backups, ".snapshot-"),
    ]
}

/// Whether `name` is a staging directory name that only this code creates: the prefix followed
/// by a 128-bit nonce in 32 lowercase hex digits.
fn staging_name(name: &std::ffi::OsStr, prefix: &str) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(prefix))
        .is_some_and(|nonce| {
            nonce.len() == 32
                && nonce
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Removes the private staging directories that an interrupted upload, restore, or backup left
/// behind, with the snapshot copies and hard links to the database inside them. Call it only
/// while holding the exclusive data lock: every process that stages holds the data lock, so no
/// directory can still be in use. Symbolic links and other names are left alone. Each removal
/// is logged with its random name, which carries no data.
pub(crate) fn remove_stale_staging(database: &Path) -> usize {
    let mut removed = 0;
    for (directory, prefix) in staging_locations(database) {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(
                    reason_code = io_code(&error),
                    "could not inspect a directory for interrupted staging"
                );
                continue;
            }
        };
        let mut changed = false;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !staging_name(&name, prefix) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            match fs::remove_dir_all(entry.path()) {
                Ok(()) => {
                    changed = true;
                    removed += 1;
                    tracing::info!(
                        name = %name.to_string_lossy(),
                        "removed a staging directory that an interrupted upload, restore, or backup left behind"
                    );
                }
                Err(error) => tracing::warn!(
                    name = %name.to_string_lossy(),
                    reason_code = io_code(&error),
                    "could not remove an interrupted staging directory"
                ),
            }
        }
        if changed
            && File::open(&directory)
                .and_then(|handle| handle.sync_all())
                .is_err()
        {
            tracing::warn!("could not sync a directory after removing interrupted staging");
        }
    }
    removed
}

/// Restore a snapshot while the ShortCircuit server is stopped.
pub async fn restore_snapshot(
    database: &Path,
    source: &Path,
) -> Result<RestoreOutcome, RestoreError> {
    let lock = Arc::new(data_lock(database, true)?);
    remove_stale_staging(database);
    if pending::has_pending_work(database)? {
        return Err(invalid_input(
            "a browser restore is pending; start ShortCircuit to process it or discard it in the admin interface",
        )
        .into());
    }
    restore_snapshot_locked(database, source, lock).await
}

async fn restore_snapshot_locked(
    database: &Path,
    source: &Path,
    lock: Arc<File>,
) -> Result<RestoreOutcome, RestoreError> {
    restore_with(database, source, lock, crate::store::migrator()).await
}

/// Validates, upgrades, scrubs, and activates a private copy of `source`. The live database
/// changes only in the final rename, so a snapshot that fails any step, including its upgrade,
/// leaves the live database and its rollback state untouched.
async fn restore_with(
    database: &Path,
    source: &Path,
    lock: Arc<File>,
    migrator: &Migrator,
) -> Result<RestoreOutcome, RestoreError> {
    let directory = fs::canonicalize(parent(database))?;
    let filename = database
        .file_name()
        .ok_or_else(|| invalid_input("database path needs a filename"))?;
    let database = directory.join(filename);
    checked_metadata(&lock, &sibling(&database, ".lock")?)?;
    if let (Some(live), Some(backup)) = (regular_metadata(&database)?, regular_metadata(source)?)
        && same_file(&live, &backup)
    {
        return Err(invalid_input("restore source must differ from the live database").into());
    }
    // Activation writes the staged copy, the copy that the final `VACUUM` makes, and a rollback
    // snapshot of the live database, all on the data volume.
    let snapshot_bytes = fs::metadata(source)?.len();
    crate::resources::ensure_space(
        &directory,
        activation_bytes(snapshot_bytes, live_bytes(&database)),
    )?;
    let source = source.to_owned();
    let staged =
        tokio::task::spawn_blocking(move || Stage::copy_source(&directory, &source)).await??;

    let mut schemas = Schemas::new(&staged.directory, migrator).await?;
    let (schema_version, created_at) = validate_snapshot(&staged.incoming, &mut schemas).await?;
    let current_version = schemas.current_version();
    // Upgrade the staged copy, never the live database, so a failure cannot leave it half-migrated.
    let upgraded_to = if schema_version < current_version {
        upgrade_snapshot(&staged.incoming, schema_version, &schemas).await?;
        Some(current_version)
    } else {
        None
    };
    scrub_snapshot(&staged.incoming).await?;
    // The rows of the copy that will become the live database get the write rules last.
    check_content(&staged.incoming).await?;
    checkpoint_live(&database).await?;

    let previous = regular_metadata(&database)?;
    let candidate = if previous.is_some() {
        rollback_snapshot(&database, &staged.directory, &mut schemas)
            .await
            .ok()
    } else {
        None
    };
    let rollback_is_snapshot = candidate.is_some();

    // Keep the offline lock until the blocking activation has finished, even on cancellation.
    let rollback = tokio::task::spawn_blocking(move || {
        let _lock = lock;
        staged.activate(&database, previous.as_ref(), candidate.as_deref())
    })
    .await??;
    Ok(RestoreOutcome {
        rollback,
        rollback_is_snapshot,
        schema_version,
        upgraded_to,
        created_at,
    })
}

/// Bytes a restore writes while it takes effect for a snapshot of `snapshot` bytes and a live
/// database of `live` bytes: the staged copy, the copy that the final `VACUUM` makes, and the
/// rollback snapshot.
fn activation_bytes(snapshot: u64, live: u64) -> u64 {
    snapshot.saturating_mul(2).saturating_add(live)
}

/// The size of the live database and its write-ahead log.
fn live_bytes(database: &Path) -> u64 {
    let size = |path: &Path| fs::metadata(path).map_or(0, |metadata| metadata.len());
    size(database) + sibling(database, "-wal").map_or(0, |wal| size(&wal))
}

/// The largest browser upload that the data volume can take now: the upload and its check copy,
/// and then, at the restart that applies it, what activation writes beside the staged upload.
/// `None` when free space is unknown.
pub(crate) fn upload_allowance(database: &Path) -> Option<u64> {
    let available = crate::resources::available_bytes(parent(database))?;
    let live = live_bytes(database);
    // Peak use is the upload plus the larger of its check copy and activation: 3N + L.
    Some(
        available
            .saturating_sub(crate::resources::RESERVE_BYTES)
            .saturating_sub(live)
            / 3,
    )
}

struct Stage {
    directory: PathBuf,
    incoming: PathBuf,
    nonce: u128,
}

impl Stage {
    fn copy_source(directory: &Path, source: &Path) -> io::Result<Self> {
        if sidecars_present(source)? {
            return Err(invalid_data("snapshot must be a standalone SQLite backup"));
        }
        let mut source_file = open_regular(source)?;
        let metadata = source_file.metadata()?;
        check_snapshot_header(&mut source_file, &metadata)?;
        source_file.seek(SeekFrom::Start(0))?;

        let stage = Self::reserve(directory)?;
        copy_private(&mut source_file, &metadata, &stage.incoming)?;
        if sidecars_present(source)? {
            return Err(invalid_data(
                "snapshot acquired journal files during restore",
            ));
        }
        Ok(stage)
    }

    fn reserve(directory: &Path) -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|_| io::Error::other("restore staging name generation failed"))?;
        let nonce = u128::from_ne_bytes(bytes);
        let directory = directory.join(format!(".restore-{nonce:032x}"));
        DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self {
            incoming: directory.join("incoming.sqlite"),
            directory,
            nonce,
        })
    }

    fn activate(
        self,
        database: &Path,
        previous: Option<&Metadata>,
        rollback_snapshot: Option<&Path>,
    ) -> io::Result<Option<PathBuf>> {
        if sidecars_present(database)? || sidecars_present(&self.incoming)? {
            return Err(invalid_data("database still has SQLite journal files"));
        }
        let directory = File::open(parent(database))?;
        let staging_directory = File::open(&self.directory)?;
        File::open(&self.incoming)?.sync_all()?;

        let preserved = self.directory.join("previous.sqlite");
        let mut rollback = RollbackFile(None);
        if let Some(metadata) = previous {
            let mut original = open_regular(database)?;
            if !unchanged(metadata, &original.metadata()?) {
                return Err(invalid_data("live database changed during restore"));
            }
            original.sync_all()?;
            fs::hard_link(database, &preserved)?;
            if !same_file(metadata, &checked_metadata(&original, &preserved)?) {
                return Err(invalid_data("live database changed during restore"));
            }

            let path = sibling(database, &format!(".rollback-{:032x}.sqlite", self.nonce))?;
            if let Some(snapshot) = rollback_snapshot {
                fs::hard_link(snapshot, &path)?;
            } else {
                let copy = self.directory.join("rollback.sqlite");
                copy_private(&mut original, metadata, &copy)?;
                fs::hard_link(&copy, &path)?;
            }
            rollback.0 = Some(path);
            directory.sync_all()?;
        }
        staging_directory.sync_all()?;

        let live_unchanged = match (previous, regular_metadata(database)?.as_ref()) {
            (Some(before), Some(now)) => unchanged(before, now),
            (None, None) => true,
            _ => false,
        };
        if !live_unchanged || sidecars_present(database)? {
            return Err(invalid_data("live database changed during restore"));
        }
        fs::rename(&self.incoming, database)?;
        if let Err(error) = directory.sync_all() {
            let revert = if rollback.0.is_some() {
                fs::rename(&preserved, database)
            } else {
                fs::remove_file(database)
            };
            if let Err(revert_error) = revert.and_then(|()| directory.sync_all()) {
                let rollback = rollback.0.take();
                return Err(io::Error::other(format!(
                    "restore activation could not be synced ({error}). \
                     Automatic rollback could not be confirmed ({revert_error}). \
                     Saved previous database: {rollback:?}"
                )));
            }
            return Err(error);
        }
        Ok(rollback.0.take())
    }
}

struct RollbackFile(Option<PathBuf>);

impl Drop for RollbackFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
            let _ = File::open(parent(path)).and_then(|directory| directory.sync_all());
        }
    }
}

fn check_snapshot_header(file: &mut File, metadata: &Metadata) -> io::Result<()> {
    if !(100..=MAX_SNAPSHOT_BYTES).contains(&metadata.len()) {
        return Err(invalid_data(
            "snapshot size is outside the supported bounds",
        ));
    }
    let mut header = [0; 100];
    file.read_exact(&mut header)?;
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [1, 1] {
        return Err(invalid_data("snapshot is not a standalone SQLite backup"));
    }
    Ok(())
}

async fn rollback_snapshot(
    database: &Path,
    staging_directory: &Path,
    schemas: &mut Schemas<'_>,
) -> Result<PathBuf, RestoreError> {
    let source = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(database)
                .read_only(true)
                .immutable(true)
                .pragma("trusted_schema", "OFF"),
        )
        .await?;
    let candidate =
        crate::backup::create_snapshot(&source, &staging_directory.join("rollback")).await;
    source.close().await;
    let candidate = candidate?;
    if fs::metadata(&candidate)?.len() > MAX_SNAPSHOT_BYTES {
        return Err(invalid_data("rollback snapshot exceeds the supported size").into());
    }
    validate_snapshot(&candidate, schemas).await?;
    Ok(candidate)
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// The schema and migration rows that the embedded migrations produce in an empty database.
struct Canonical {
    schema: Vec<SchemaRow>,
    migrations: Vec<MigrationRow>,
}

/// Reference schemas for validation, built from the embedded migrations in a private directory.
struct Schemas<'m> {
    directory: PathBuf,
    migrator: &'m Migrator,
    current: Canonical,
    older: Option<(i64, Canonical)>,
}

impl<'m> Schemas<'m> {
    async fn new(directory: &Path, migrator: &'m Migrator) -> Result<Self, RestoreError> {
        let current = build_canonical(&directory.join("canonical.sqlite"), migrator, None).await?;
        if current.migrations.is_empty() {
            return Err(invalid_data("application schema has no migrations").into());
        }
        Ok(Self {
            directory: directory.to_owned(),
            migrator,
            current,
            older: None,
        })
    }

    fn current_version(&self) -> i64 {
        self.current
            .migrations
            .last()
            .map_or(0, |migration| migration.0)
    }

    async fn at(&mut self, version: i64) -> Result<&Canonical, RestoreError> {
        if version == self.current_version() {
            return Ok(&self.current);
        }
        if self
            .older
            .as_ref()
            .is_none_or(|(built, _)| *built != version)
        {
            let path = self.directory.join(format!("canonical-{version}.sqlite"));
            let _ = fs::remove_file(&path);
            let canonical = build_canonical(&path, self.migrator, Some(version)).await?;
            self.older = Some((version, canonical));
        }
        Ok(&self.older.as_ref().expect("built above").1)
    }
}

async fn build_canonical(
    path: &Path,
    migrator: &Migrator,
    version: Option<i64>,
) -> Result<Canonical, RestoreError> {
    let pool = single_connection(
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Delete)
            .foreign_keys(true),
    )
    .await?;
    let migrated = match version {
        Some(version) => migrator.run_to(version, &pool).await,
        None => migrator.run(&pool).await,
    };
    let result = match migrated {
        Ok(()) => read_canonical(&pool).await.map_err(Into::into),
        Err(error) => Err(error.into()),
    };
    pool.close().await;
    result
}

async fn single_connection(options: SqliteConnectOptions) -> Result<SqlitePool, sqlx::Error> {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
}

async fn read_canonical(pool: &SqlitePool) -> Result<Canonical, sqlx::Error> {
    let schema =
        sqlx::query_as("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
            .fetch_all(pool)
            .await?;
    let migrations = sqlx::query_as(
        "SELECT version, description, CASE WHEN success = 1 THEN 1 ELSE 0 END, checksum
         FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await?;
    Ok(Canonical { schema, migrations })
}

/// A connection for checking a private copy of a snapshot, never the uploaded file or the live
/// database. SQLite omits CHECK constraints from the schema of a read-only connection, so the
/// file is opened read-write, and `query_only` refuses every write.
fn private_check(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .pragma("query_only", "ON")
        .pragma("trusted_schema", "OFF")
        .pragma("cell_size_check", "ON")
}

/// Checks a private copy of a snapshot at its own schema version: the migration rows must be
/// an exact prefix of the embedded migrations, from `MIN_RESTORE_SCHEMA` up to the current
/// version, the schema must match what those migrations produce, and the file must pass the
/// SQLite integrity and foreign-key checks. Returns the snapshot's schema version and creation
/// time.
async fn validate_snapshot(
    incoming: &Path,
    schemas: &mut Schemas<'_>,
) -> Result<(i64, i64), RestoreError> {
    let budget = Budget::for_file(incoming)?;
    let mut snapshot = budget.connect(&private_check(incoming)).await?;
    let result = check_snapshot(&mut snapshot, schemas).await;
    snapshot.close().await?;
    result.map_err(|error| budget.explain(error))
}

/// The order matters: SQLite evaluates views, virtual tables, statistics, and the expressions
/// of indexes and constraints that a file defines when their tables are read or checked. So
/// the schema objects are inspected first, from `sqlite_schema` alone. Then only the migration
/// table, proven to be the ordinary table sqlx creates, is checked and read, and the whole
/// schema is compared with the reference before the integrity check reads every table.
async fn check_snapshot(
    snapshot: &mut SqliteConnection,
    schemas: &mut Schemas<'_>,
) -> Result<(i64, i64), RestoreError> {
    check_schema_objects(snapshot, &schemas.current.schema).await?;
    let migrations_integrity: String =
        sqlx::query_scalar("PRAGMA integrity_check(_sqlx_migrations)")
            .fetch_one(&mut *snapshot)
            .await?;
    if migrations_integrity != "ok" {
        return Err(INTEGRITY.into());
    }
    let current = &schemas.current.migrations;
    let current_version = schemas.current_version();
    let actual_migrations = sqlx::query_as::<_, MigrationRow>(
        "SELECT version, description, CASE WHEN success = 1 THEN 1 ELSE 0 END, checksum
         FROM _sqlx_migrations ORDER BY version LIMIT ?",
    )
    .bind((current.len() + 1) as i64)
    .fetch_all(&mut *snapshot)
    .await
    .map_err(|_| NO_MIGRATION_HISTORY)?;
    // Name both schema versions so an operator knows which release can restore the file.
    let found = actual_migrations
        .last()
        .map(|migration| migration.0)
        .ok_or(NO_MIGRATION_HISTORY)?;
    if found > current_version {
        return Err(SchemaRefusal::Newer {
            found,
            current: current_version,
        }
        .into());
    }
    if !current.starts_with(&actual_migrations) {
        return Err(SchemaRefusal::Mismatch.into());
    }
    if found < MIN_RESTORE_SCHEMA {
        return Err(SchemaRefusal::Older {
            found,
            current: current_version,
        }
        .into());
    }

    check_schema(snapshot, &schemas.at(found).await?.schema).await?;
    check_database(snapshot).await?;
    let versions: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT id, format_version, schema_version, created_at
         FROM shortcircuit_backup_metadata LIMIT 2",
    )
    .fetch_all(&mut *snapshot)
    .await?;
    let [(1, 1, schema_version, created_at)] = versions.as_slice() else {
        return Err(METADATA.into());
    };
    if *schema_version != found || *created_at < 0 {
        return Err(METADATA.into());
    }
    Ok((*schema_version, *created_at))
}

/// Refuses, from `sqlite_schema` alone, every object that ShortCircuit never creates and that
/// SQLite would evaluate or interpret on a later read: views, virtual tables, statistics tables,
/// and DDL in any other form than SQLite stores for ordinary tables, indexes, and triggers. The
/// migration table and everything defined on it must equal the reference exactly.
async fn check_schema_objects(
    snapshot: &mut SqliteConnection,
    reference: &[SchemaRow],
) -> Result<(), RestoreError> {
    let objects = sqlx::query_as::<_, SchemaRow>(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name LIMIT ?",
    )
    .bind(MAX_SCHEMA_OBJECTS + 1)
    .fetch_all(&mut *snapshot)
    .await?;
    if objects.len() > MAX_SCHEMA_OBJECTS as usize {
        return Err(UNSUPPORTED_OBJECTS.into());
    }
    for (kind, name, table, sql) in &objects {
        let ddl = sql.as_deref();
        let plain = match kind.as_str() {
            "table" => ddl.is_some_and(|ddl| ddl.starts_with("CREATE TABLE ")),
            "index" => ddl.is_none_or(|ddl| {
                ddl.starts_with("CREATE INDEX ") || ddl.starts_with("CREATE UNIQUE INDEX ")
            }),
            "trigger" => ddl.is_some_and(|ddl| ddl.starts_with("CREATE TRIGGER ")),
            _ => false,
        };
        let statistics = [name, table].iter().any(|value| {
            value
                .get(..11)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sqlite_stat"))
        });
        if !plain || statistics {
            return Err(UNSUPPORTED_OBJECTS.into());
        }
    }
    let on_migrations = |rows: &[SchemaRow]| -> Vec<SchemaRow> {
        rows.iter()
            .filter(|(_, name, table, _)| {
                name.eq_ignore_ascii_case(MIGRATIONS_TABLE)
                    || table.eq_ignore_ascii_case(MIGRATIONS_TABLE)
            })
            .cloned()
            .collect()
    };
    let expected = on_migrations(reference);
    if expected.is_empty() || on_migrations(&objects) != expected {
        return Err(MIGRATION_TABLE.into());
    }
    Ok(())
}

/// Requires the snapshot marker plus exactly the reference schema objects.
async fn check_schema(
    snapshot: &mut SqliteConnection,
    schema: &[SchemaRow],
) -> Result<(), RestoreError> {
    let mut actual_schema = sqlx::query_as::<_, SchemaRow>(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name LIMIT ?",
    )
    .bind((schema.len() + 2) as i64)
    .fetch_all(&mut *snapshot)
    .await?;
    let marker = actual_schema
        .iter()
        .position(|(kind, name, table, sql)| {
            kind == "table"
                && name == MARKER_NAME
                && table == MARKER_NAME
                && sql
                    .as_deref()
                    .is_some_and(|ddl| ddl.split_whitespace().eq(MARKER_SQL.split_whitespace()))
        })
        .ok_or(FORMAT_MARKER)?;
    actual_schema.remove(marker);
    if actual_schema.as_slice() != schema {
        return Err(SCHEMA_MISMATCH.into());
    }
    Ok(())
}

/// Applies the remaining migrations to a private copy of a validated older snapshot, the way
/// startup upgrades a live database, then requires the current schema and migration rows.
async fn upgrade_snapshot(
    path: &Path,
    found: i64,
    schemas: &Schemas<'_>,
) -> Result<(), RestoreError> {
    let current = schemas.current_version();
    let refusal = SchemaRefusal::UpgradeFailed { found, current };
    let budget = Budget::for_file(path)?;
    let mut connection = budget
        .connect(
            &SqliteConnectOptions::new()
                .filename(path)
                .journal_mode(SqliteJournalMode::Delete)
                .synchronous(SqliteSynchronous::Full)
                .foreign_keys(true),
        )
        .await?;
    // `run_direct` is what `run` calls; it takes the connection without the `Acquire` bound,
    // whose lifetime would make this future not `Send`.
    let migrated = schemas
        .migrator
        .run_direct(None, &mut connection, false)
        .await;
    connection.close().await?;
    if migrated.is_err() {
        return Err(budget.explain(refusal.into()));
    }

    let mut upgraded = budget.connect(&private_check(path)).await?;
    let result = async {
        let migrations = sqlx::query_as::<_, MigrationRow>(
            "SELECT version, description, CASE WHEN success = 1 THEN 1 ELSE 0 END, checksum
             FROM _sqlx_migrations ORDER BY version LIMIT ?",
        )
        .bind((schemas.current.migrations.len() + 1) as i64)
        .fetch_all(&mut upgraded)
        .await?;
        if migrations != schemas.current.migrations {
            return Err(RestoreError::from(refusal));
        }
        check_schema(&mut upgraded, &schemas.current.schema).await?;
        check_database(&mut upgraded).await
    }
    .await;
    upgraded.close().await?;
    result.map_err(|error| budget.explain(error))
}

/// Applies the write rules to the rows of a private copy at the current schema. See `content`.
async fn check_content(path: &Path) -> Result<(), RestoreError> {
    let budget = Budget::for_file(path)?;
    let mut snapshot = budget.connect(&private_check(path)).await?;
    let result = content::check(&mut snapshot).await;
    snapshot.close().await?;
    result.map_err(|error| budget.explain(error))
}

/// Whether a restore was refused because a row holds a value that no write path accepts.
pub(crate) fn content_refused(error: &(dyn Error + Send + Sync + 'static)) -> bool {
    error
        .downcast_ref::<Refusal>()
        .is_some_and(|refusal| content::REFUSALS.contains(refusal))
}

async fn scrub_snapshot(path: &Path) -> Result<(), RestoreError> {
    let budget = Budget::for_file(path)?;
    let mut snapshot = budget
        .connect(
            &SqliteConnectOptions::new()
                .filename(path)
                .journal_mode(SqliteJournalMode::Delete)
                .synchronous(SqliteSynchronous::Full)
                .foreign_keys(true)
                .pragma("trusted_schema", "OFF")
                .pragma("secure_delete", "ON"),
        )
        .await?;
    let result = scrub(&mut snapshot).await;
    snapshot.close().await?;
    result.map_err(|error| budget.explain(error))
}

async fn scrub(snapshot: &mut SqliteConnection) -> Result<(), RestoreError> {
    let mut transaction = snapshot.begin().await?;
    sqlx::raw_sql(
        "DELETE FROM admin_sessions;
         DELETE FROM admin_bootstrap;
         DROP TABLE shortcircuit_backup_metadata;",
    )
    .execute(&mut *transaction)
    .await?;
    // Outbound work queued in the snapshot belongs to an earlier timeline.
    crate::notifications::after_restore(&mut *transaction).await?;
    crate::titles::discard_pending(&mut *transaction).await?;
    crate::previews::discard_pending(&mut *transaction).await?;
    // Outgoing integrations start only when the restoring installation turns them on, even if
    // the file carries saved switches or webhook credentials.
    crate::runtime_settings::scrub_snapshot(&mut transaction).await?;
    transaction.commit().await?;
    // Rebuild the file to discard free pages belonging to older temporary credentials.
    sqlx::query("VACUUM").execute(&mut *snapshot).await?;
    check_database(snapshot).await
}

/// The full SQLite integrity check, which also compares every index with its table and checks
/// UNIQUE, NOT NULL, and CHECK constraints, followed by the foreign-key check.
async fn check_database(connection: &mut SqliteConnection) -> Result<(), RestoreError> {
    let result: String = sqlx::query_scalar("PRAGMA integrity_check(1)")
        .fetch_one(&mut *connection)
        .await?;
    if result != "ok" {
        return Err(INTEGRITY.into());
    }
    if sqlx::query("PRAGMA foreign_key_check")
        .fetch_optional(connection)
        .await?
        .is_some()
    {
        return Err(FOREIGN_KEYS.into());
    }
    Ok(())
}

async fn checkpoint_live(database: &Path) -> Result<(), RestoreError> {
    let Some(_) = regular_metadata(database)? else {
        if sidecars_present(database)? {
            return Err(invalid_data("journal files exist without a live database").into());
        }
        return Ok(());
    };
    if !sidecars_present(database)? {
        return Ok(());
    }

    let mut live = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(database)
            .busy_timeout(Duration::from_secs(2))
            .pragma("trusted_schema", "OFF"),
    )
    .await?;
    let (busy, frames, checkpointed): (i64, i64, i64) =
        sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&mut live)
            .await?;
    live.close().await?;
    if busy != 0 || frames != checkpointed || sidecars_present(database)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "could not checkpoint and close the live SQLite journal",
        )
        .into());
    }
    Ok(())
}

fn copy_private(source: &mut File, metadata: &Metadata, target: &Path) -> io::Result<()> {
    let mut target = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let mut bounded = (&mut *source).take(metadata.len().saturating_add(1));
    let count = io::copy(&mut bounded, &mut target)?;
    if count != metadata.len() || !unchanged(metadata, &source.metadata()?) {
        return Err(invalid_data("database changed while copying"));
    }
    target.sync_all()
}

fn sidecars_present(path: &Path) -> io::Result<bool> {
    let mut found = false;
    for suffix in SIDECARS {
        found |= regular_metadata(&sibling(path, suffix)?)?.is_some();
    }
    Ok(found)
}

fn regular_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(invalid_input(
            "database and journal paths must be regular files",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_regular(path: &Path) -> io::Result<File> {
    let before = regular_metadata(path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "database file is missing"))?;
    let file = File::open(path)?;
    if !same_file(&before, &checked_metadata(&file, path)?) {
        return Err(invalid_data("database file changed while opening"));
    }
    Ok(file)
}

fn checked_metadata(file: &File, path: &Path) -> io::Result<Metadata> {
    let metadata = file.metadata()?;
    if regular_metadata(path)?.is_some_and(|current| same_file(&metadata, &current)) {
        return Ok(metadata);
    }
    Err(invalid_data("database file changed while opening"))
}

fn same_file(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev() && first.ino() == second.ino()
}

fn unchanged(first: &Metadata, second: &Metadata) -> bool {
    same_file(first, second)
        && first.len() == second.len()
        && first.mtime() == second.mtime()
        && first.mtime_nsec() == second.mtime_nsec()
}

fn sibling(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let mut filename = path
        .file_name()
        .ok_or_else(|| invalid_input("database path needs a filename"))?
        .to_os_string();
    filename.push(suffix);
    Ok(path.with_file_name(filename))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    use sqlx::{
        SqlSafeStr,
        migrate::{Migration, MigrationType},
    };

    async fn database(path: &Path, slug: &str) -> SqlitePool {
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

    async fn link_slug(path: &Path) -> String {
        let pool = crate::open_database(path).await.unwrap();
        let result = sqlx::query_scalar("SELECT slug FROM links")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        result
    }

    /// Writes a verified snapshot of a database that stops at `version`, with one link.
    pub(super) async fn snapshot_at(directory: &Path, version: i64, slug: &str) -> PathBuf {
        let source = directory.join(format!("schema-{version}-{slug}.sqlite"));
        let pool = crate::store::open_database_at_version(&source, version).await;
        sqlx::query(
            "INSERT INTO links (host, slug, target) VALUES ('go.example', ?, 'https://target.example')",
        )
        .bind(slug)
        .execute(&pool)
        .await
        .unwrap();
        let snapshot = crate::backup::create_snapshot(&pool, &directory.join("snapshots"))
            .await
            .unwrap();
        pool.close().await;
        snapshot
    }

    pub(super) fn current_version() -> i64 {
        crate::store::migrator()
            .iter()
            .map(|m| m.version)
            .max()
            .unwrap()
    }

    /// The embedded migrations plus one that fails once any link exists. It succeeds on the
    /// empty reference database, so only the upgrade of a snapshot with data fails.
    pub(super) fn failing_upgrade() -> Migrator {
        let mut migrations: Vec<Migration> = crate::store::migrator().iter().cloned().collect();
        migrations.push(Migration::new(
            current_version() + 1,
            "upgrade guard".into(),
            MigrationType::Simple,
            "CREATE TABLE upgrade_guard (id INTEGER PRIMARY KEY CHECK (id < 0)) STRICT;
             INSERT INTO upgrade_guard SELECT id FROM links;"
                .into_sql_str(),
            false,
        ));
        Migrator::with_migrations(migrations)
    }

    fn refusal(error: &RestoreError) -> Option<SchemaRefusal> {
        error.downcast_ref::<SchemaRefusal>().copied()
    }

    fn leftovers(directory: &Path) -> Vec<String> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".rollback-") || name.starts_with(".restore-"))
            .collect()
    }

    #[tokio::test]
    async fn older_supported_snapshots_restore_and_upgrade_before_activation() {
        let current = current_version();
        for version in [MIN_RESTORE_SCHEMA, 11, 24] {
            let directory = tempfile::tempdir().unwrap();
            let live = directory.path().join("data").join("live.sqlite");
            database(&live, "live").await.close().await;
            let snapshot = snapshot_at(directory.path(), version, "restored").await;
            let mut source =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&snapshot))
                    .await
                    .unwrap();
            sqlx::raw_sql(
                "INSERT INTO admin_accounts (username, password_hash) VALUES ('owner', '$argon2id$test-hash');
                 INSERT INTO admin_sessions (token_hash, account_id, created_at, last_seen_at)
                     VALUES (zeroblob(32), 1, unixepoch(), unixepoch());",
            )
            .execute(&mut source)
            .await
            .unwrap();
            source.close().await.unwrap();

            let outcome = restore_snapshot(&live, &snapshot).await.unwrap();
            assert_eq!(outcome.schema_version, version);
            assert_eq!(
                outcome.upgraded_to,
                (version < current).then_some(current),
                "schema {version}"
            );
            assert!(outcome.rollback_is_snapshot);
            assert_eq!(link_slug(&outcome.rollback.unwrap()).await, "live");

            // Startup finds nothing left to migrate, so it writes no pre-upgrade snapshot.
            let pool = crate::open_database(&live).await.unwrap();
            let state: (i64, i64, i64, String) = sqlx::query_as(
                "SELECT (SELECT max(version) FROM _sqlx_migrations WHERE success = 1),
                        (SELECT count(*) FROM admin_sessions),
                        (SELECT count(*) FROM sqlite_schema WHERE name = 'shortcircuit_backup_metadata'),
                        (SELECT slug FROM links)",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            pool.close().await;
            assert_eq!(state, (current, 0, 0, "restored".to_owned()));
            assert!(!live.with_file_name("backups").exists());
        }
    }

    #[tokio::test]
    async fn every_supported_schema_passes_validation_of_a_private_copy() {
        let directory = tempfile::tempdir().unwrap();
        let migrator = crate::store::migrator();
        let mut schemas = Schemas::new(directory.path(), migrator).await.unwrap();
        // Every embedded schema version. Versions need not be contiguous.
        let versions: Vec<i64> = migrator
            .iter()
            .map(|migration| migration.version)
            .filter(|version| *version >= MIN_RESTORE_SCHEMA)
            .collect();
        assert_eq!(versions.last().copied(), Some(current_version()));
        for version in versions {
            let snapshot = snapshot_at(directory.path(), version, "restored").await;
            let original = fs::read(&snapshot).unwrap();
            let (found, created_at) = validate_snapshot(&snapshot, &mut schemas).await.unwrap();
            assert_eq!(found, version);
            assert!(created_at > 0);
            assert_eq!(fs::read(&snapshot).unwrap(), original, "schema {version}");
        }
    }

    #[tokio::test]
    async fn sqlite_work_stops_when_its_budget_expires_or_is_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("budget.sqlite");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let endless = "WITH RECURSIVE steps(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM steps)
                       SELECT count(*) FROM steps";

        let budget = Budget::new(Duration::from_millis(200));
        let mut connection = budget.connect(&options).await.unwrap();
        let started = Instant::now();
        let error = sqlx::query_scalar::<_, i64>(endless)
            .fetch_one(&mut connection)
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        let error = budget.explain(error.into());
        assert_eq!(error.downcast_ref::<Refusal>(), Some(&TIME_LIMIT));
        assert_eq!(reason_code(error.as_ref()), "time_limit");
        connection.close().await.unwrap();

        // An abandoned step, such as an upload whose request ended, stops its statement.
        let budget = Budget::new(Duration::from_secs(3600));
        let state = Arc::downgrade(&budget.state);
        let mut connection = budget.connect(&options).await.unwrap();
        let running = async move {
            let _budget = budget;
            sqlx::query_scalar::<_, i64>(endless)
                .fetch_one(&mut connection)
                .await
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(200), running)
                .await
                .is_err()
        );
        let started = Instant::now();
        while state.upgrade().is_some() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "statement kept running"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn schema_objects_are_inspected_before_any_table_is_read() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("data").join("live.sqlite");
        database(&live, "live").await.close().await;
        let original = fs::read(&live).unwrap();
        let cases = [
            (
                "CREATE TABLE copied AS SELECT * FROM _sqlx_migrations;
                 DROP TABLE _sqlx_migrations;
                 CREATE VIEW _sqlx_migrations AS SELECT * FROM copied;",
                "unsupported_objects",
            ),
            (
                "CREATE VIEW endless AS WITH RECURSIVE steps(i) AS
                     (SELECT 1 UNION ALL SELECT i + 1 FROM steps) SELECT count(*) FROM steps;",
                "unsupported_objects",
            ),
            (
                "CREATE VIRTUAL TABLE shapes USING rtree(id, x0, x1);",
                "unsupported_objects",
            ),
            (
                "CREATE INDEX links_by_slug ON links (slug); ANALYZE;",
                "unsupported_objects",
            ),
            (
                "CREATE INDEX costly ON _sqlx_migrations (length(zeroblob(1000000)));",
                "migration_table",
            ),
            (
                "CREATE TRIGGER noisy AFTER INSERT ON _sqlx_migrations BEGIN SELECT 1; END;",
                "migration_table",
            ),
            (
                "CREATE TABLE unexpected (id INTEGER PRIMARY KEY);",
                "schema_mismatch",
            ),
        ];
        for (index, (sql, code)) in cases.into_iter().enumerate() {
            let snapshot =
                snapshot_at(directory.path(), current_version(), &format!("case{index}")).await;
            let mut connection =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&snapshot))
                    .await
                    .unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            let started = Instant::now();
            let error = restore_snapshot(&live, &snapshot).await.unwrap_err();
            assert_eq!(reason_code(error.as_ref()), code, "{sql}: {error}");
            assert!(started.elapsed() < Duration::from_secs(60), "{sql}");
            assert_eq!(fs::read(&live).unwrap(), original);
            assert!(leftovers(live.parent().unwrap()).is_empty());
            fs::remove_file(&snapshot).unwrap();
        }
    }

    #[test]
    fn reason_codes_carry_no_data() {
        let refused: RestoreError = SchemaRefusal::Newer {
            found: 40,
            current: 29,
        }
        .into();
        assert_eq!(reason_code(refused.as_ref()), "schema_newer");
        let missing: RestoreError =
            io::Error::new(io::ErrorKind::NotFound, "/private/path/file.sqlite").into();
        assert_eq!(reason_code(missing.as_ref()), "not_found");
        let corrupt: RestoreError =
            invalid_data("snapshot is not a standalone SQLite backup").into();
        assert_eq!(reason_code(corrupt.as_ref()), "invalid_file");
        let database: RestoreError = sqlx::Error::PoolClosed.into();
        assert_eq!(reason_code(database.as_ref()), "database");
        let integrity: RestoreError = INTEGRITY.into();
        assert_eq!(reason_code(integrity.as_ref()), "integrity");
    }

    #[tokio::test]
    async fn unsupported_snapshot_schemas_are_refused_and_leave_live_bytes_unchanged() {
        let current = current_version();
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("data").join("live.sqlite");
        database(&live, "live").await.close().await;
        let original = fs::read(&live).unwrap();

        let tamper = |path: PathBuf, sql: String| async move {
            let mut snapshot =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
                    .await
                    .unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&mut snapshot)
                .await
                .unwrap();
            snapshot.close().await.unwrap();
            path
        };
        let newer = tamper(
            snapshot_at(directory.path(), current, "newer").await,
            format!(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                 VALUES ({}, 'future', 1, zeroblob(48), 0)",
                current + 1
            ),
        )
        .await;
        let checksum = tamper(
            snapshot_at(directory.path(), 11, "checksum").await,
            "UPDATE _sqlx_migrations SET checksum = zeroblob(48) WHERE version = 5".to_owned(),
        )
        .await;
        let description = tamper(
            snapshot_at(directory.path(), current, "description").await,
            "UPDATE _sqlx_migrations SET description = 'renamed' WHERE version = 1".to_owned(),
        )
        .await;
        let too_old = snapshot_at(directory.path(), MIN_RESTORE_SCHEMA - 1, "old").await;

        for (snapshot, expected) in [
            (
                newer,
                SchemaRefusal::Newer {
                    found: current + 1,
                    current,
                },
            ),
            (checksum, SchemaRefusal::Mismatch),
            (description, SchemaRefusal::Mismatch),
            (
                too_old,
                SchemaRefusal::Older {
                    found: MIN_RESTORE_SCHEMA - 1,
                    current,
                },
            ),
        ] {
            let error = restore_snapshot(&live, &snapshot).await.unwrap_err();
            assert_eq!(refusal(&error), Some(expected), "{error}");
            assert_eq!(fs::read(&live).unwrap(), original);
            assert!(leftovers(live.parent().unwrap()).is_empty());
        }
    }

    #[tokio::test]
    async fn a_failed_upgrade_leaves_the_live_database_and_rollback_state_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("data").join("live.sqlite");
        database(&live, "live").await.close().await;
        let original = fs::read(&live).unwrap();
        let snapshot = snapshot_at(directory.path(), current_version(), "restored").await;
        let snapshot_bytes = fs::read(&snapshot).unwrap();

        let migrator = failing_upgrade();
        let lock = Arc::new(data_lock(&live, true).unwrap());
        let error = restore_with(&live, &snapshot, lock, &migrator)
            .await
            .unwrap_err();
        assert_eq!(
            refusal(&error),
            Some(SchemaRefusal::UpgradeFailed {
                found: current_version(),
                current: current_version() + 1,
            })
        );
        assert_eq!(fs::read(&live).unwrap(), original);
        assert_eq!(fs::read(&snapshot).unwrap(), snapshot_bytes);
        assert!(leftovers(live.parent().unwrap()).is_empty());
        assert_eq!(link_slug(&live).await, "live");
    }

    #[tokio::test]
    async fn holding_a_shared_lock_prevents_an_offline_restore() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("live.sqlite");
        database(&live, "live").await.close().await;
        let original = fs::read(&live).unwrap();
        let lock = data_lock(&live, false).unwrap();
        assert_eq!(lock.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let likewise = data_lock(&live, false).unwrap();

        let error = restore_snapshot(&live, &directory.path().join("absent.sqlite"))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&live).unwrap(), original);
        drop((likewise, lock));
    }

    #[tokio::test]
    async fn row_content_that_no_write_accepts_is_refused_at_upload_and_restore() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("data").join("live.sqlite");
        database(&live, "original").await.close().await;
        let source = database(&directory.path().join("source.sqlite"), "restored").await;
        sqlx::raw_sql(
            "INSERT INTO domains (host, origin, root_target) VALUES
                ('go.example', 'https://go.example', 'https://example.test/home');
             INSERT INTO link_redirect_policies (link_id, status, forward_query, forward_path, rules)
                 VALUES (1, 302, 0, 0, '[{\"target\":\"https://example.test/rule\",\"conditions\":[]}]');
             INSERT INTO link_protection (link_id, password_hash) VALUES
                 (1, '$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA');",
        )
        .execute(&source)
        .await
        .unwrap();
        let clean = crate::backup::create_snapshot(&source, &directory.path().join("backups"))
            .await
            .unwrap();
        source.close().await;
        let costly = "$argon2id$v=19$m=4194304,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA\
                      $AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let cases = [
            (
                "UPDATE links SET target = 'javascript:alert(1)//https://example.test/'".to_owned(),
                "invalid_destination",
            ),
            (
                "UPDATE links SET host = 'GO.example'".to_owned(),
                "invalid_destination",
            ),
            (
                "UPDATE link_redirect_policies SET rules =
                     '[{\"target\":\"data:text/html,x\",\"conditions\":[]}]'"
                    .to_owned(),
                "invalid_destination",
            ),
            (
                "UPDATE domains SET root_target = 'javascript:void(0)'".to_owned(),
                "invalid_destination",
            ),
            (
                "UPDATE domains SET origin = 'https://attacker.example'".to_owned(),
                "invalid_origin",
            ),
            (
                "INSERT INTO link_history (link_id, actor_kind, actor_label, action, previous)
                 VALUES (1, 'admin', 'Owner', 'metadata',
                         json_object('kind', 'metadata', 'value', hex(zeroblob(600000))))"
                    .to_owned(),
                "oversized_content",
            ),
            (
                format!("UPDATE link_protection SET password_hash = '{costly}'"),
                "password_cost",
            ),
            (
                format!(
                    "INSERT INTO admin_accounts (username, password_hash) VALUES ('owner', '{costly}')"
                ),
                "password_cost",
            ),
        ];
        let before = fs::read(&live).unwrap();
        for (index, (tamper, code)) in cases.iter().enumerate() {
            let snapshot = directory.path().join(format!("tampered-{index}.sqlite"));
            fs::copy(&clean, &snapshot).unwrap();
            let mut connection =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&snapshot))
                    .await
                    .unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(tamper.clone()))
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();

            // A browser upload runs the same check and is refused before anything is staged.
            // Each validation rebuilds the reference schema, so two cases cover that path.
            if index == 0 || index == cases.len() - 1 {
                let pending = PendingUpload::reserve(&live).unwrap();
                fs::copy(&snapshot, pending.path()).unwrap();
                let refused = pending.validate().await.err().expect(code);
                assert_eq!(reason_code(refused.as_ref()), *code, "{tamper}");
                assert!(content_refused(refused.as_ref()));
            }
            // The offline restore refuses the same rows and leaves the live database alone.
            let refused = restore_snapshot(&live, &snapshot).await.unwrap_err();
            assert_eq!(reason_code(refused.as_ref()), *code, "{tamper}");
            assert_eq!(fs::read(&live).unwrap(), before);
        }
        restore_snapshot(&live, &clean).await.unwrap();
        assert_eq!(link_slug(&live).await, "restored");
    }

    #[tokio::test]
    async fn restores_and_backups_need_free_space_beyond_a_reserve() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("data").join("live.sqlite");
        database(&live, "original").await.close().await;
        let source = database(&directory.path().join("source.sqlite"), "restored").await;
        let backups = directory.path().join("backups");
        fs::create_dir_all(&backups).unwrap();
        let low = crate::resources::test_space::limit(&backups, 1024 * 1024);
        let refused = crate::backup::create_snapshot(&source, &backups)
            .await
            .unwrap_err();
        assert!(crate::resources::storage_full(refused.as_ref()));
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 0);
        drop(low);
        let snapshot = crate::backup::create_snapshot(&source, &backups)
            .await
            .unwrap();
        source.close().await;

        let data = live.parent().unwrap();
        let low = crate::resources::test_space::limit(data, 1024 * 1024);
        let before = fs::read(&live).unwrap();
        let error = restore_snapshot(&live, &snapshot).await.unwrap_err();
        assert_eq!(reason_code(error.as_ref()), "storage_full");
        assert_eq!(fs::read(&live).unwrap(), before);
        assert!(fs::read_dir(data).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("restore-")
        }));
        drop(low);
        let _enough =
            crate::resources::test_space::limit(data, crate::resources::RESERVE_BYTES * 2);
        restore_snapshot(&live, &snapshot).await.unwrap();
        assert_eq!(link_slug(&live).await, "restored");
    }

    #[tokio::test]
    async fn a_valid_restore_replaces_the_database_and_preserves_a_private_rollback() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("live.sqlite");
        let unclean_source = directory.path().join("unclean-source.sqlite");
        let old = database(&unclean_source, "original").await;
        // Copy the main file and committed journal before the normal close checkpoints them.
        fs::copy(&unclean_source, &live).unwrap();
        fs::copy(
            sibling(&unclean_source, "-wal").unwrap(),
            sibling(&live, "-wal").unwrap(),
        )
        .unwrap();
        old.close().await;
        let source_pool = database(&directory.path().join("source.sqlite"), "restored").await;
        sqlx::query(
            "INSERT INTO qr_templates (name, size, foreground, background, transparent, correction, quiet_zone, frame)
             VALUES ('Print', 512, '002040', 'fff4e0', 1, 'H', 8, 'outline')",
        )
        .execute(&source_pool)
        .await
        .unwrap();
        let snapshot =
            crate::backup::create_snapshot(&source_pool, &directory.path().join("backups"))
                .await
                .unwrap();
        source_pool.close().await;
        let mut source =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&snapshot))
                .await
                .unwrap();
        sqlx::raw_sql(
            "INSERT INTO admin_accounts (username, password_hash) VALUES ('owner', '$argon2id$test-hash');
             INSERT INTO admin_sessions (token_hash, account_id, created_at, last_seen_at)
                 VALUES (zeroblob(32), 1, unixepoch(), unixepoch());
             INSERT INTO admin_bootstrap (kind, token_hash, expires_at)
                 VALUES ('setup', zeroblob(32), unixepoch() + 7200);",
        )
        .execute(&mut source)
        .await
        .unwrap();
        source.close().await.unwrap();

        let outcome = restore_snapshot(&live, &snapshot).await.unwrap();
        assert!(outcome.schema_version > 0);
        assert!(outcome.created_at > 0);
        assert!(outcome.rollback_is_snapshot);
        let rollback = outcome.rollback.unwrap();
        assert_eq!(
            fs::metadata(&rollback).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let rollback_check = directory.path().join("rollback-check.sqlite");
        let checked = restore_snapshot(&rollback_check, &rollback).await.unwrap();
        assert!(checked.rollback.is_none());
        assert_eq!(link_slug(&rollback_check).await, "original");
        assert_eq!(link_slug(&live).await, "restored");

        let pool = crate::open_database(&live).await.unwrap();
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM admin_sessions),
                    (SELECT count(*) FROM admin_bootstrap),
                    (SELECT count(*) FROM sqlite_schema WHERE name = 'shortcircuit_backup_metadata')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(counts, (0, 0, 0));
        let template: (String, i64, String, String, bool, String, i64, String) = sqlx::query_as(
            "SELECT name, size, foreground, background, transparent, correction, quiet_zone, frame FROM qr_templates",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            template,
            (
                "Print".to_owned(),
                512,
                "002040".to_owned(),
                "fff4e0".to_owned(),
                true,
                "H".to_owned(),
                8,
                "outline".to_owned(),
            )
        );
    }

    #[tokio::test]
    async fn damaged_live_data_is_preserved_as_a_raw_rollback() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("live.sqlite");
        let original = b"damaged database fixture";
        fs::write(&live, original).unwrap();
        let source_pool = database(&directory.path().join("source.sqlite"), "restored").await;
        let snapshot =
            crate::backup::create_snapshot(&source_pool, &directory.path().join("backups"))
                .await
                .unwrap();

        let outcome = restore_snapshot(&live, &snapshot).await.unwrap();
        assert!(!outcome.rollback_is_snapshot);
        assert_eq!(fs::read(outcome.rollback.unwrap()).unwrap(), original);
        assert_eq!(link_slug(&live).await, "restored");
    }

    #[tokio::test]
    async fn an_extra_schema_object_leaves_live_bytes_and_rollback_state_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("live.sqlite");
        database(&live, "live").await.close().await;
        let original = fs::read(&live).unwrap();
        let source_pool = database(&directory.path().join("source.sqlite"), "candidate").await;
        let snapshot =
            crate::backup::create_snapshot(&source_pool, &directory.path().join("backups"))
                .await
                .unwrap();
        let mut source =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&snapshot))
                .await
                .unwrap();
        sqlx::query("CREATE TABLE unexpected (id INTEGER PRIMARY KEY)")
            .execute(&mut source)
            .await
            .unwrap();
        source.close().await.unwrap();

        assert!(restore_snapshot(&live, &snapshot).await.is_err());
        assert_eq!(fs::read(&live).unwrap(), original);
        assert!(!fs::read_dir(directory.path()).unwrap().any(|entry| {
            let name = entry.unwrap().file_name();
            name.to_string_lossy().contains(".rollback-")
        }));
    }
}
