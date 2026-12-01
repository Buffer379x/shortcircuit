use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::RandomState},
    future::Future,
    hash::BuildHasher,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::PathBuf,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::http::{HeaderMap, header};
use serde::{Deserialize, Serialize};
use sqlx::{Executor, QueryBuilder, Sqlite, SqlitePool};
use tokio::{
    sync::{Mutex, Notify, mpsc, watch},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};
use url::{Host, Url};

use crate::{
    history,
    input::normalize_host,
    rate_limit::ClientKey,
    resources::{self, StorageStatus},
    supervisor,
};

const QUEUE_CAPACITY: usize = 1024;
/// Distinct daily-total keys coalesced while the queue is full. Each holds one host name and a
/// few static categories, so the table stays below about 2 MiB.
const MAX_COALESCED_KEYS: usize = 4096;
// Larger batches amortize the synchronous commit when a burst fills the queue.
const BATCH_SIZE: usize = 256;
const BATCH_WINDOW: Duration = Duration::from_millis(25);
/// Detail rows stored per UTC minute across all hosts. Further events in that minute still
/// count in the daily totals.
pub(crate) const DETAIL_ROWS_PER_MINUTE: u64 = 600;
/// Detail rows stored per UTC day across all hosts.
pub(crate) const DETAIL_ROWS_PER_DAY: u64 = 200_000;
/// One client network (an IPv4 /24 or an IPv6 /48) may always take this share of the minute and
/// day budgets: a thirty-second, 18 rows per minute and 6,250 per day. The share is small, so
/// the half that is left to light users needs many networks to use up.
const CLIENT_SHARE_DIVISOR: u64 = 32;
/// Beyond its share, a client network takes detail rows only while this part of the window's
/// budget is still unused, so it is left to other clients: a half. One network alone can thus
/// take up to half of a window while others are quiet, and using up a whole window takes at
/// least 17 networks (the first takes the open half, each further one its own share).
const CLIENT_RESERVE_DIVISOR: u64 = 2;
/// Client networks tracked per UTC day for the shares. A full table drops networks with few rows.
const MAX_TRACKED_CLIENTS: usize = 4096;
/// How often the writer rechecks free space on the data filesystem.
const STORAGE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const RETENTION_INTERVAL: Duration = Duration::from_secs(3600);
/// The pause before the next retention run when a run ended with expired rows left.
const RETENTION_BACKLOG_PAUSE: Duration = Duration::from_secs(60);
/// Deletion time of one retention run. A larger backlog continues after the backlog pause.
const RETENTION_RUN_BUDGET: Duration = Duration::from_secs(20);
const PRUNE_BATCH_SIZE: u64 = 512;
/// Pause between retention chunks, so the writer can take the write lock in between.
pub(crate) const PRUNE_PAUSE: Duration = Duration::from_millis(10);
const MAX_HEADER_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub(crate) enabled: bool,
    pub(crate) referrers: bool,
    pub(crate) classify: bool,
    pub(crate) honor_dnt: bool,
    pub(crate) detail_days: i64,
    pub(crate) aggregate_days: i64,
}

#[derive(Clone, Copy, sqlx::FromRow)]
struct Snapshot {
    #[sqlx(flatten)]
    settings: Settings,
    generation: i64,
}

struct Shared {
    snapshot: RwLock<Snapshot>,
    changes: Mutex<()>,
    dropped: Arc<AtomicU64>,
    /// Events lost because a batch could not be written, a subset of `dropped`.
    failed: AtomicU64,
    /// Unix seconds of the last loss warning, to log at most once a minute.
    warned_at: AtomicU64,
    /// Detail rows not stored because a detail budget or share was used up, storage was low, or
    /// the event was coalesced while the queue was full. Their visits are still in the daily
    /// totals.
    detail_skipped: AtomicU64,
    /// Set while free space on the data filesystem is below the low-storage threshold. Detail
    /// rows pause; daily totals continue.
    storage_low: AtomicBool,
    /// Set while the last retention run ended with expired rows left.
    retention_behind: AtomicBool,
    /// Set once a writer run has written the queue after its stop signal or the queue's end.
    drained: AtomicBool,
    /// Keys client networks for the detail shares with a per-process seed, so the writer never
    /// holds an address.
    clients: RandomState,
    /// Daily increments of events that found the queue full, at most [`MAX_COALESCED_KEYS`].
    coalesced: std::sync::Mutex<CoalescedTable>,
    /// Wakes the writer when the first increment is coalesced.
    coalesced_ready: Notify,
    /// Makes the next batch write panic, to test supervision.
    #[cfg(test)]
    panic_next_write: AtomicBool,
}

impl Shared {
    fn report_loss(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let last = self.warned_at.load(Ordering::Relaxed);
        if now >= last.saturating_add(60)
            && self
                .warned_at
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            tracing::warn!(
                dropped = self.dropped.load(Ordering::Relaxed),
                write_failures = self.failed.load(Ordering::Relaxed),
                "analytics events were not recorded; redirects were not affected"
            );
        }
    }
}

impl Shared {
    fn new(snapshot: Snapshot) -> Self {
        Self {
            snapshot: RwLock::new(snapshot),
            changes: Mutex::new(()),
            dropped: Arc::new(AtomicU64::new(0)),
            failed: AtomicU64::new(0),
            warned_at: AtomicU64::new(0),
            detail_skipped: AtomicU64::new(0),
            storage_low: AtomicBool::new(false),
            retention_behind: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            clients: RandomState::new(),
            coalesced: std::sync::Mutex::new(CoalescedTable::default()),
            coalesced_ready: Notify::new(),
            #[cfg(test)]
            panic_next_write: AtomicBool::new(false),
        }
    }

    /// The detail-share key of a client: its IPv4 /24 or IPv6 /48 network, so rotating addresses
    /// inside one network does not add shares. Requests without a reliable address share one key.
    fn client_key(&self, client: ClientKey) -> u64 {
        let network = match client {
            ClientKey::Address(address) | ClientKey::Network(address) => match address {
                IpAddr::V4(address) => IpAddr::V4(Ipv4Addr::from(u32::from(address) & 0xffff_ff00)),
                IpAddr::V6(address) => {
                    IpAddr::V6(Ipv6Addr::from(u128::from(address) & (u128::MAX << 80)))
                }
            },
            _ => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        };
        self.clients.hash_one(network)
    }

    /// Adds an event to the coalesced daily increments. Returns false when the table is full and
    /// the event has a new key.
    fn coalesce(&self, event: &Event) -> bool {
        let mut coalesced = self
            .coalesced
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if coalesced.closed {
            return false;
        }
        let key = event.coalesced();
        let first = coalesced.counts.is_empty();
        if let Some(count) = coalesced.counts.get_mut(&key) {
            *count += 1;
        } else if coalesced.counts.len() < MAX_COALESCED_KEYS {
            coalesced.counts.insert(key, 1);
        } else {
            return false;
        }
        drop(coalesced);
        if first {
            self.coalesced_ready.notify_one();
        }
        true
    }

    fn take_coalesced(&self) -> Vec<(Coalesced, u64)> {
        let mut coalesced = self
            .coalesced
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut coalesced.counts).into_iter().collect()
    }

    /// Takes the last increments when the writer stops; later events count as dropped.
    fn close_coalesced(&self) -> Vec<(Coalesced, u64)> {
        let mut coalesced = self
            .coalesced
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        coalesced.closed = true;
        std::mem::take(&mut coalesced.counts).into_iter().collect()
    }

    fn snapshot(&self) -> Snapshot {
        *self.snapshot.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, next: Snapshot) {
        let mut current = self
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if next.generation >= current.generation {
            *current = next;
        }
    }
}

#[derive(Clone)]
pub struct DroppedCounter(Arc<AtomicU64>);

impl DroppedCounter {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Instance-wide recording status for authenticated diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Health {
    /// Events dropped since startup because the queue and the coalescing table were full, or a
    /// write failed.
    pub(crate) dropped: u64,
    /// Detail rows not stored since startup; their visits are in the daily totals.
    pub(crate) detail_skipped: u64,
    /// True while low free storage pauses detail rows.
    pub(crate) detail_paused: bool,
    /// True while expired rows remain and retention runs again after a short pause.
    pub(crate) retention_behind: bool,
    pub(crate) detail_limit_per_minute: u64,
    pub(crate) detail_limit_per_day: u64,
}

/// A read-only view of the recording status that does not keep the writer alive.
#[derive(Clone)]
pub(crate) struct HealthReader(Arc<Shared>);

impl HealthReader {
    pub(crate) fn read(&self) -> Health {
        let shared = &self.0;
        Health {
            dropped: shared.dropped.load(Ordering::Relaxed),
            detail_skipped: shared.detail_skipped.load(Ordering::Relaxed),
            detail_paused: shared.storage_low.load(Ordering::Relaxed),
            retention_behind: shared.retention_behind.load(Ordering::Relaxed),
            detail_limit_per_minute: DETAIL_ROWS_PER_MINUTE,
            detail_limit_per_day: DETAIL_ROWS_PER_DAY,
        }
    }
}

#[derive(Clone)]
pub struct Analytics {
    pool: SqlitePool,
    queue: mpsc::Sender<Event>,
    shared: Arc<Shared>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Redirect,
    Blocked,
    Missing,
    /// A domain root request answered by the domain's root destination.
    RootFallback,
    /// A domain root request without a usable root destination.
    RootMissing,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Redirect => "redirect",
            Self::Blocked => "blocked",
            Self::Missing => "missing",
            Self::RootFallback => "root_fallback",
            Self::RootMissing => "root_missing",
        }
    }

    /// Unmatched requests carry no link and have unbounded cardinality, so they are only
    /// counted in the daily totals and never stored as detail rows.
    fn keeps_detail(self) -> bool {
        !matches!(self, Self::Missing | Self::RootMissing)
    }
}

struct Event {
    generation: i64,
    occurred_at: i64,
    /// The client network's key for the detail shares.
    client_key: u64,
    host: String,
    link_id: Option<i64>,
    kind: Kind,
    client: Client,
    referrer: Option<String>,
}

impl Event {
    fn rollup_key(&self) -> RollupKey<'_> {
        (
            self.occurred_at.div_euclid(86_400),
            self.link_id.unwrap_or(0),
            self.host.as_str(),
            self.kind.as_str(),
            self.client.visit_class,
            self.client.browser,
            self.client.os,
            self.client.device,
            self.client.traffic_source,
        )
    }

    /// The daily total this event adds to, for coalescing while the queue is full.
    fn coalesced(&self) -> Coalesced {
        Coalesced {
            generation: self.generation,
            day: self.occurred_at.div_euclid(86_400),
            link_id: self.link_id,
            host: self.host.clone(),
            kind: self.kind,
            visit_class: self.client.visit_class,
            browser: self.client.browser,
            os: self.client.os,
            device: self.client.device,
            traffic_source: self.client.traffic_source,
        }
    }
}

#[derive(Default)]
struct CoalescedTable {
    counts: HashMap<Coalesced, u64>,
    /// Set once the writer has stopped.
    closed: bool,
}

/// The daily-total key of events that found the queue full. Only the categories of the daily
/// totals are kept; referrer, time, and client network are dropped.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Coalesced {
    generation: i64,
    day: i64,
    link_id: Option<i64>,
    host: String,
    kind: Kind,
    visit_class: &'static str,
    browser: &'static str,
    os: &'static str,
    device: &'static str,
    traffic_source: &'static str,
}

impl Coalesced {
    fn rollup_key(&self) -> RollupKey<'_> {
        (
            self.day,
            self.link_id.unwrap_or(0),
            self.host.as_str(),
            self.kind.as_str(),
            self.visit_class,
            self.browser,
            self.os,
            self.device,
            self.traffic_source,
        )
    }
}

struct Client {
    visit_class: &'static str,
    source: &'static str,
    browser: &'static str,
    os: &'static str,
    device: &'static str,
    traffic_source: &'static str,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            visit_class: "unknown",
            source: "unknown",
            browser: "unknown",
            os: "unknown",
            device: "unknown",
            traffic_source: "unknown",
        }
    }
}

enum Change {
    Settings(Settings),
    Clear,
}

/// The writer's queue end, detail budget, current batch, and the coalesced increments taken for
/// it. They outlive one writer run, so a writer restarted after a panic continues with the
/// queued events and counts the batch and increments it was writing as lost.
struct WriterState {
    receiver: mpsc::Receiver<Event>,
    budget: DetailBudget,
    batch: Vec<Event>,
    coalesced: Vec<(Coalesced, u64)>,
}

/// How the analytics queue ended at shutdown, from [`AnalyticsJobs::finish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finished {
    /// The writer had stopped after a failure, so the last pass wrote its queue.
    pub restarting: bool,
    /// Events that could not be written since the stop signal. They count as dropped.
    pub lost: u64,
}

/// The background jobs of analytics: the queue writer, retention, and the storage check.
#[derive(Clone)]
pub struct AnalyticsJobs {
    pool: SqlitePool,
    shared: Arc<Shared>,
    writer: Arc<Mutex<WriterState>>,
    directory: Option<PathBuf>,
}

impl AnalyticsJobs {
    /// One run of the queue writer. It writes batches until every `Analytics` clone is dropped
    /// or `stop` is set. On `stop` it closes the queue, so later events count as dropped, writes
    /// what is queued, and returns.
    pub fn writer(&self, stop: watch::Receiver<bool>) -> impl Future<Output = ()> + Send + use<> {
        let (pool, shared, state) = (
            self.pool.clone(),
            Arc::clone(&self.shared),
            Arc::clone(&self.writer),
        );
        async move {
            let mut state = state.lock_owned().await;
            let WriterState {
                receiver,
                budget,
                batch,
                coalesced,
            } = &mut *state;
            // A batch left by a run that panicked could fail the same way again.
            let lost = batch.len() as u64 + coalesced.iter().map(|(_, count)| count).sum::<u64>();
            if lost > 0 {
                batch.clear();
                coalesced.clear();
                shared.dropped.fetch_add(lost, Ordering::Relaxed);
                shared.failed.fetch_add(lost, Ordering::Relaxed);
                shared.report_loss();
            }
            let pending = Pending { batch, coalesced };
            run_writer(&pool, &shared, budget, receiver, pending, stop).await;
            shared.drained.store(true, Ordering::Relaxed);
        }
    }

    /// Events lost to failed writes since startup, to compare before and after shutdown.
    pub fn write_failures(&self) -> u64 {
        self.shared.failed.load(Ordering::Relaxed)
    }

    /// The writer's last pass at shutdown, after its supervised task has ended: it closes the
    /// queue, counts a batch left by a panic as lost, and writes what is still queued or
    /// coalesced. That is nothing when the writer drained the queue itself, but a writer stopped
    /// while it waited to restart after a panic leaves the queue to this pass. `failures` is
    /// [`Self::write_failures`] from before the stop signal.
    pub async fn finish(&self, failures: u64) -> Finished {
        let restarting = !self.shared.drained.load(Ordering::Relaxed);
        let (_stopped, stop) = watch::channel(true);
        self.writer(stop).await;
        Finished {
            restarting,
            lost: self.write_failures().saturating_sub(failures),
        }
    }

    /// Retention at startup and then hourly, until `stop` is set.
    pub fn retention(
        &self,
        stop: watch::Receiver<bool>,
    ) -> impl Future<Output = ()> + Send + use<> {
        run_retention(
            self.pool.clone(),
            Arc::clone(&self.shared),
            RetentionTiming::DEFAULT,
            stop,
        )
    }

    /// The free-space check of the data filesystem, until `stop` is set.
    pub fn storage_check(
        &self,
        stop: watch::Receiver<bool>,
    ) -> impl Future<Output = ()> + Send + use<> {
        run_storage_check(
            self.pool.clone(),
            self.directory.clone(),
            Arc::clone(&self.shared),
            stop,
        )
    }
}

impl Analytics {
    /// Starts recording with its writer, retention, and storage check in plain tasks. The
    /// returned handle ends once every `Analytics` clone is dropped and the queue is written.
    pub async fn start(pool: SqlitePool) -> Result<(Self, JoinHandle<()>), sqlx::Error> {
        let (analytics, jobs) = Self::prepare(pool).await?;
        // Retention and the storage check run in their own tasks, so a long cleanup never holds
        // up event ingestion. The returned handle covers all of them: the writer drains the
        // queue, then stops the others.
        let (stop_background, background_stopped) = watch::channel(false);
        let retention = AbortOnDrop(tokio::spawn(jobs.retention(background_stopped.clone())));
        let storage = AbortOnDrop(tokio::spawn(jobs.storage_check(background_stopped)));
        // This writer stops only when the queue closes.
        let (keep_writer, writer_stop) = watch::channel(false);
        let writer = jobs.writer(writer_stop);
        let worker = tokio::spawn(async move {
            let (mut retention, mut storage) = (retention, storage);
            writer.await;
            drop(keep_writer);
            stop_background.send_replace(true);
            let _ = (&mut retention.0).await;
            let _ = (&mut storage.0).await;
        });
        Ok((analytics, worker))
    }

    /// Opens recording and returns the background jobs that the caller runs, for example under
    /// supervision. The queue and the detail budget belong to [`AnalyticsJobs`], so a restarted
    /// writer continues with the events already queued.
    pub async fn prepare(pool: SqlitePool) -> Result<(Self, AnalyticsJobs), sqlx::Error> {
        let snapshot = load_snapshot(&pool).await?;
        let shared = Arc::new(Shared::new(snapshot));
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let budget = DetailBudget::resume(&pool).await;
        let jobs = AnalyticsJobs {
            directory: data_directory(&pool),
            pool: pool.clone(),
            shared: Arc::clone(&shared),
            writer: Arc::new(Mutex::new(WriterState {
                receiver,
                budget,
                batch: Vec::with_capacity(BATCH_SIZE),
                coalesced: Vec::new(),
            })),
        };
        Ok((
            Self {
                pool,
                queue,
                shared,
            },
            jobs,
        ))
    }

    pub(crate) fn settings(&self) -> Settings {
        self.shared.snapshot().settings
    }

    pub(crate) async fn save_settings(&self, settings: Settings) -> Result<Settings, sqlx::Error> {
        if !(1..=3650).contains(&settings.detail_days)
            || !(settings.detail_days..=3650).contains(&settings.aggregate_days)
        {
            return Err(sqlx::Error::InvalidArgument(
                "invalid analytics retention periods".to_owned(),
            ));
        }
        self.change(Change::Settings(settings)).await
    }

    pub(crate) async fn clear(&self) -> Result<(), sqlx::Error> {
        self.change(Change::Clear).await.map(|_| ())
    }

    async fn change(&self, change: Change) -> Result<Settings, sqlx::Error> {
        let pool = self.pool.clone();
        let shared = Arc::clone(&self.shared);
        // Run publication to completion even when the admin request is canceled.
        tokio::spawn(async move {
            let _change = shared.changes.lock().await;
            let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
            match change {
                Change::Settings(settings) => {
                    sqlx::query(
                        "UPDATE analytics_settings SET enabled = ?, referrers = ?, classify = ?,
                            honor_dnt = ?, detail_days = ?, aggregate_days = ?,
                            generation = generation + 1 WHERE id = 1",
                    )
                    .bind(settings.enabled)
                    .bind(settings.referrers)
                    .bind(settings.classify)
                    .bind(settings.honor_dnt)
                    .bind(settings.detail_days)
                    .bind(settings.aggregate_days)
                    .execute(&mut *transaction)
                    .await?;
                }
                Change::Clear => {
                    sqlx::raw_sql(
                        "UPDATE analytics_settings SET generation = generation + 1 WHERE id = 1;
                         DELETE FROM analytics_events;
                         DELETE FROM analytics_daily;",
                    )
                    .execute(&mut *transaction)
                    .await?;
                }
            }
            let snapshot = load_snapshot(&mut *transaction).await?;
            transaction.commit().await?;
            shared.update(snapshot);
            Ok(snapshot.settings)
        })
        .await
        .map_err(|error| sqlx::Error::Io(io::Error::other(error)))?
    }

    pub(crate) fn record(
        &self,
        host: &str,
        link_id: Option<i64>,
        kind: Kind,
        headers: &HeaderMap,
        client: ClientKey,
    ) {
        if let Some(mut event) = capture(self.shared.snapshot(), host, link_id, kind, headers) {
            event.client_key = self.shared.client_key(client);
            self.enqueue(event);
        }
    }

    /// Queues an event. While the queue is full, the event is added to a bounded table of daily
    /// increments instead, so the daily totals stay exact; only when that table is full too is
    /// the event dropped and counted.
    fn enqueue(&self, event: Event) {
        let event = match self.queue.try_send(event) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(event)) => event,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                self.shared.report_loss();
                return;
            }
        };
        if !self.shared.coalesce(&event) {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            self.shared.report_loss();
        }
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// A read-only view of the loss counter that does not keep the writer alive.
    pub fn dropped_counter(&self) -> DroppedCounter {
        DroppedCounter(Arc::clone(&self.shared.dropped))
    }

    /// Detail rows not stored since startup because a budget was used up or storage was low.
    pub(crate) fn detail_skipped(&self) -> u64 {
        self.shared.detail_skipped.load(Ordering::Relaxed)
    }

    pub(crate) fn health(&self) -> HealthReader {
        HealthReader(Arc::clone(&self.shared))
    }
}

/// The directory that holds the database file, for the free-space check.
fn data_directory(pool: &SqlitePool) -> Option<PathBuf> {
    let options = pool.connect_options();
    let file = options.get_filename();
    if file.as_os_str().is_empty() || file.as_os_str() == ":memory:" {
        return None;
    }
    Some(
        file.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from),
    )
}

async fn load_snapshot<'e>(
    executor: impl Executor<'e, Database = Sqlite>,
) -> Result<Snapshot, sqlx::Error> {
    sqlx::query_as(
        "SELECT enabled, referrers, classify, honor_dnt, detail_days, aggregate_days, generation
         FROM analytics_settings WHERE id = 1",
    )
    .fetch_one(executor)
    .await
}

fn capture(
    snapshot: Snapshot,
    host: &str,
    link_id: Option<i64>,
    kind: Kind,
    headers: &HeaderMap,
) -> Option<Event> {
    let settings = snapshot.settings;
    if !settings.enabled || (settings.honor_dnt && opts_out(headers)) {
        return None;
    }
    let referrer = if settings.referrers {
        referrer_host(headers)
    } else {
        None
    };
    let client = if settings.classify {
        let traffic_source = match referrer.as_deref() {
            Some(referrer) if referrer == host => "internal",
            Some(_) => "referral",
            None if settings.referrers && !headers.contains_key(header::REFERER) => "direct",
            None => "unknown",
        };
        classify(headers, traffic_source)
    } else {
        Client::default()
    };
    let occurred_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Some(Event {
        generation: snapshot.generation,
        occurred_at: i64::try_from(occurred_at).unwrap_or(i64::MAX),
        client_key: 0,
        host: host.to_owned(),
        link_id,
        kind,
        client,
        referrer,
    })
}

/// Whether the visitor asks not to be tracked: `DNT: 1` or the Global Privacy Control signal
/// `Sec-GPC: 1`. Both follow the same setting.
fn opts_out(headers: &HeaderMap) -> bool {
    ["dnt", "sec-gpc"].into_iter().any(|name| {
        headers
            .get_all(name)
            .iter()
            .any(|value| value.to_str().is_ok_and(|value| value.trim() == "1"))
    })
}

fn referrer_host(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::REFERER)?.to_str().ok()?;
    if value.len() > MAX_HEADER_BYTES {
        return None;
    }
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    match url.host()? {
        Host::Domain(host) => normalize_host(host),
        Host::Ipv4(_) | Host::Ipv6(_) => None,
    }
}

fn classify(headers: &HeaderMap, traffic_source: &'static str) -> Client {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.len() <= MAX_HEADER_BYTES)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let contains = |markers: &[&str]| markers.iter().any(|marker| agent.contains(*marker));
    if preview_hint(headers)
        || contains(&[
            "facebookexternalhit",
            "slackbot",
            "discordbot",
            "twitterbot",
            "telegrambot",
            "linkedinbot",
            "whatsapp/",
        ])
    {
        return Client {
            visit_class: "bot",
            source: "preview",
            traffic_source: "preview",
            ..Client::default()
        };
    }
    if contains(&[
        "bot",
        "crawl",
        "spider",
        "headless",
        "monitor",
        "curl/",
        "wget/",
        "python-requests/",
    ]) {
        return Client {
            visit_class: "bot",
            source: "bot",
            traffic_source: "automated",
            ..Client::default()
        };
    }

    let browser = if contains(&["edge/", "edg/", "edga/", "edgios/"]) {
        "edge"
    } else if contains(&["opera", "opr/", "opios/"]) {
        "opera"
    } else if contains(&["firefox/", "fxios/"]) {
        "firefox"
    } else if contains(&["chrome/", "chromium/", "crios/"]) {
        "chrome"
    } else if contains(&["safari/"]) {
        "safari"
    } else {
        "unknown"
    };
    let os = if contains(&["windows"]) {
        "windows"
    } else if contains(&["android"]) {
        "android"
    } else if contains(&["iphone", "ipad", "ipod"]) {
        "ios"
    } else if contains(&["cros"]) {
        "chromeos"
    } else if contains(&["macintosh", "mac os x"]) {
        "macos"
    } else if contains(&["linux"]) {
        "linux"
    } else {
        "unknown"
    };
    let device = if contains(&["ipad", "tablet"]) {
        "tablet"
    } else if contains(&["mobile", "iphone", "ipod", "windows phone"]) {
        "mobile"
    } else if os == "android" {
        "tablet"
    } else if os == "unknown" {
        "unknown"
    } else {
        "desktop"
    };
    Client {
        visit_class: if browser == "unknown" {
            "unknown"
        } else {
            "human"
        },
        source: browser,
        browser,
        os,
        device,
        traffic_source,
    }
}

fn preview_hint(headers: &HeaderMap) -> bool {
    ["sec-purpose", "purpose"].into_iter().any(|name| {
        headers.get_all(name).iter().any(|value| {
            value.to_str().is_ok_and(|value| {
                value.len() <= MAX_HEADER_BYTES
                    && value.split(';').any(|token| {
                        ["prefetch", "prerender", "preview"]
                            .iter()
                            .any(|purpose| token.trim().eq_ignore_ascii_case(purpose))
                    })
            })
        })
    })
}

/// Global detail-row budget per UTC minute and UTC day, with a share per client network. The
/// writer is the only user, so the counters need no synchronization.
struct DetailBudget {
    per_minute: u64,
    per_day: u64,
    minute: i64,
    minute_used: u64,
    day: i64,
    day_used: u64,
    shares: Option<Shares>,
}

/// Detail rows per client network in the current day, bounded to [`MAX_TRACKED_CLIENTS`].
struct Shares {
    minute_share: u64,
    day_share: u64,
    /// Past its share, a client takes rows only while the window has used less than this.
    minute_open: u64,
    day_open: u64,
    clients: HashMap<u64, ClientUse>,
}

#[derive(Clone, Copy, Default)]
struct ClientUse {
    minute: i64,
    minute_used: u64,
    day_used: u64,
}

impl Shares {
    fn new(per_minute: u64, per_day: u64) -> Self {
        Self {
            minute_share: per_minute / CLIENT_SHARE_DIVISOR,
            day_share: per_day / CLIENT_SHARE_DIVISOR,
            minute_open: per_minute - per_minute / CLIENT_RESERVE_DIVISOR,
            day_open: per_day - per_day / CLIENT_RESERVE_DIVISOR,
            clients: HashMap::new(),
        }
    }

    fn admits(&self, client: u64, minute: i64, minute_used: u64, day_used: u64) -> bool {
        let used = self.clients.get(&client).copied().unwrap_or_default();
        let client_minute = if used.minute == minute {
            used.minute_used
        } else {
            0
        };
        (client_minute < self.minute_share || minute_used < self.minute_open)
            && (used.day_used < self.day_share || day_used < self.day_open)
    }

    fn take(&mut self, client: u64, minute: i64, per_day: u64) {
        if self.clients.len() >= MAX_TRACKED_CLIENTS && !self.clients.contains_key(&client) {
            // At most half of the tracked networks can hold this many rows of one day, so the
            // networks that matter for the shares stay.
            let floor = per_day.saturating_mul(2) / MAX_TRACKED_CLIENTS as u64;
            self.clients.retain(|_, used| used.day_used >= floor);
        }
        let used = self.clients.entry(client).or_default();
        if used.minute != minute {
            used.minute = minute;
            used.minute_used = 0;
        }
        used.minute_used += 1;
        used.day_used += 1;
    }
}

impl DetailBudget {
    /// A budget without client shares.
    fn new(per_minute: u64, per_day: u64) -> Self {
        Self {
            per_minute,
            per_day,
            minute: -1,
            minute_used: 0,
            day: -1,
            day_used: 0,
            shares: None,
        }
    }

    /// The same budget with a share per client network: one network always gets a
    /// thirty-second of each window and more only while half of the window is still unused.
    fn with_client_shares(mut self) -> Self {
        self.shares = Some(Shares::new(self.per_minute, self.per_day));
        self
    }

    /// Continues the current minute and day from the stored rows, so a restart does not reset
    /// the budget. Client shares start over.
    async fn resume(pool: &SqlitePool) -> Self {
        let mut budget =
            Self::new(DETAIL_ROWS_PER_MINUTE, DETAIL_ROWS_PER_DAY).with_client_shares();
        let used = sqlx::query_as::<_, (i64, i64, i64, i64)>(
            "SELECT unixepoch() / 60, unixepoch() / 86400,
                    count(*) FILTER (WHERE occurred_at >= unixepoch() / 60 * 60),
                    count(*)
             FROM analytics_events WHERE occurred_at >= unixepoch() / 86400 * 86400",
        )
        .fetch_one(pool)
        .await;
        if let Ok((minute, day, minute_used, day_used)) = used {
            budget.minute = minute;
            budget.day = day;
            budget.minute_used = u64::try_from(minute_used).unwrap_or_default();
            budget.day_used = u64::try_from(day_used).unwrap_or_default();
        }
        budget
    }

    /// Takes one detail row for an event of `client` at `occurred_at`, or returns false when the
    /// minute or the day is used up, or the client is past its share while little is left. A late
    /// event counts against the current window. An event more than an hour before the current
    /// window means the clock was set back, so the windows start over instead of staying in the
    /// future until the clock catches up.
    fn take(&mut self, occurred_at: i64, client: u64) -> bool {
        let (minute, day) = (occurred_at.div_euclid(60), occurred_at.div_euclid(86_400));
        if minute < self.minute - CLOCK_STEP_MINUTES {
            self.minute = minute;
            self.minute_used = 0;
            self.day = day;
            self.day_used = 0;
            if let Some(shares) = &mut self.shares {
                shares.clients.clear();
            }
        }
        if day > self.day {
            self.day = day;
            self.day_used = 0;
            if let Some(shares) = &mut self.shares {
                shares.clients.clear();
            }
        }
        if minute > self.minute {
            self.minute = minute;
            self.minute_used = 0;
        }
        if self.minute_used >= self.per_minute || self.day_used >= self.per_day {
            return false;
        }
        if let Some(shares) = &mut self.shares {
            if !shares.admits(client, self.minute, self.minute_used, self.day_used) {
                return false;
            }
            shares.take(client, self.minute, self.per_day);
        }
        self.minute_used += 1;
        self.day_used += 1;
        true
    }
}

/// A backward jump of the event clock beyond this many minutes is treated as a clock change.
const CLOCK_STEP_MINUTES: i64 = 60;

/// The events a writer run is writing, kept in [`WriterState`] so a panic cannot lose them
/// uncounted.
struct Pending<'a> {
    batch: &'a mut Vec<Event>,
    coalesced: &'a mut Vec<(Coalesced, u64)>,
}

impl Pending<'_> {
    /// Writes the batch with `increments`, then forgets both.
    async fn write(
        &mut self,
        pool: &SqlitePool,
        shared: &Shared,
        budget: &mut DetailBudget,
        increments: Vec<(Coalesced, u64)>,
    ) {
        *self.coalesced = increments;
        write_or_count(pool, shared, budget, self.batch, self.coalesced).await;
        self.batch.clear();
        self.coalesced.clear();
    }
}

async fn run_writer(
    pool: &SqlitePool,
    shared: &Shared,
    budget: &mut DetailBudget,
    receiver: &mut mpsc::Receiver<Event>,
    mut pending: Pending<'_>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        supervisor::waiting(None);
        let wake = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Wake::Stop,
            received = receiver.recv_many(pending.batch, BATCH_SIZE) => {
                if received > 0 { Wake::Events } else { Wake::Closed }
            }
            () = shared.coalesced_ready.notified() => Wake::Coalesced,
        };
        match wake {
            Wake::Stop => {
                // Refuse new events, then write everything already queued.
                receiver.close();
                while receiver.recv_many(pending.batch, BATCH_SIZE).await > 0 {
                    pending.write(pool, shared, budget, Vec::new()).await;
                }
                let increments = shared.close_coalesced();
                pending.write(pool, shared, budget, increments).await;
                return;
            }
            Wake::Closed => {
                let increments = shared.close_coalesced();
                pending.write(pool, shared, budget, increments).await;
                return;
            }
            Wake::Events => {
                let deadline = Instant::now() + BATCH_WINDOW;
                while pending.batch.len() < BATCH_SIZE {
                    let remaining = BATCH_SIZE - pending.batch.len();
                    match time::timeout_at(deadline, receiver.recv_many(pending.batch, remaining))
                        .await
                    {
                        Ok(1..) => {}
                        _ => break,
                    }
                }
            }
            Wake::Coalesced => {}
        }
        let increments = shared.take_coalesced();
        pending.write(pool, shared, budget, increments).await;
    }
}

enum Wake {
    Stop,
    Closed,
    Events,
    Coalesced,
}

/// Writes a batch and counts its events as lost when the write fails.
async fn write_or_count(
    pool: &SqlitePool,
    shared: &Shared,
    budget: &mut DetailBudget,
    batch: &[Event],
    coalesced: &[(Coalesced, u64)],
) {
    if batch.is_empty() && coalesced.is_empty() {
        return;
    }
    supervisor::run_started();
    #[cfg(test)]
    assert!(
        !shared.panic_next_write.swap(false, Ordering::Relaxed),
        "synthetic writer failure"
    );
    let result = write_events(pool, shared, budget, batch, coalesced).await;
    if result.is_ok() {
        supervisor::run_finished(None);
    } else {
        supervisor::run_failed(None);
    }
    if let Err(error) = result {
        let lost = batch.len() as u64 + coalesced.iter().map(|(_, count)| count).sum::<u64>();
        shared.dropped.fetch_add(lost, Ordering::Relaxed);
        shared.failed.fetch_add(lost, Ordering::Relaxed);
        tracing::debug!(%error, "analytics batch write failed");
        shared.report_loss();
    }
}

type RollupKey<'a> = (
    i64,
    i64,
    &'a str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

/// Writes one batch in one transaction: every event into the daily totals, and detail rows only
/// for kinds that keep them, within the detail budget, and while storage is not low.
#[cfg(test)]
async fn write_batch(
    pool: &SqlitePool,
    shared: &Shared,
    budget: &mut DetailBudget,
    batch: &[Event],
) -> Result<(), sqlx::Error> {
    write_events(pool, shared, budget, batch, &[]).await
}

/// Writes queued events and coalesced daily increments in one transaction. Every event counts
/// in the daily totals. Queued events of kinds that keep detail rows also get one within the
/// detail budget and while storage is not low; coalesced events never do.
async fn write_events(
    pool: &SqlitePool,
    shared: &Shared,
    budget: &mut DetailBudget,
    batch: &[Event],
    coalesced: &[(Coalesced, u64)],
) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let snapshot = load_snapshot(&mut *transaction).await?;
    shared.update(snapshot);
    let current_generation =
        |generation: i64| snapshot.settings.enabled && generation == snapshot.generation;

    let current: Vec<_> = batch
        .iter()
        .filter(|event: &&Event| current_generation(event.generation))
        .collect();
    let coalesced: Vec<_> = coalesced
        .iter()
        .filter(|(key, _)| current_generation(key.generation))
        .collect();
    if current.is_empty() && coalesced.is_empty() {
        return transaction.commit().await;
    }

    // A link may have been deleted, moved, or opted out since its request was answered.
    let link_ids: BTreeSet<i64> = current
        .iter()
        .filter_map(|event| event.link_id)
        .chain(coalesced.iter().filter_map(|(key, _)| key.link_id))
        .collect();
    let tracked: HashMap<i64, String> = if link_ids.is_empty() {
        HashMap::new()
    } else {
        let mut links = QueryBuilder::<Sqlite>::new(
            "SELECT id, host FROM links WHERE analytics_enabled = 1 AND id IN (",
        );
        let mut ids = links.separated(", ");
        for id in link_ids {
            ids.push_bind(id);
        }
        links.push(")");
        links
            .build_query_as::<(i64, String)>()
            .fetch_all(&mut *transaction)
            .await?
            .into_iter()
            .collect()
    };
    let still_tracked = |link_id: Option<i64>, host: &str| {
        link_id.is_none_or(|id| tracked.get(&id).is_some_and(|tracked| tracked == host))
    };
    let current: Vec<_> = current
        .into_iter()
        .filter(|event| still_tracked(event.link_id, &event.host))
        .collect();
    let coalesced: Vec<_> = coalesced
        .into_iter()
        .filter(|(key, _)| still_tracked(key.link_id, &key.host))
        .collect();
    if current.is_empty() && coalesced.is_empty() {
        return transaction.commit().await;
    }

    let mut totals: BTreeMap<RollupKey<'_>, i64> = BTreeMap::new();
    for event in &current {
        *totals.entry(event.rollup_key()).or_default() += 1;
    }
    let mut skipped = 0_u64;
    for (key, count) in &coalesced {
        *totals.entry(key.rollup_key()).or_default() += i64::try_from(*count).unwrap_or(i64::MAX);
        if key.kind.keeps_detail() {
            skipped += count;
        }
    }
    let mut rollups = QueryBuilder::<Sqlite>::new(
        "INSERT INTO analytics_daily (day, link_id, host, kind, visit_class, browser, os,
                                      device, traffic_source, total) ",
    );
    rollups.push_values(totals, |mut values, (key, total)| {
        let (day, link_id, host, kind, visit_class, browser, os, device, traffic_source) = key;
        values
            .push_bind(day)
            .push_bind(link_id)
            .push_bind(host)
            .push_bind(kind)
            .push_bind(visit_class)
            .push_bind(browser)
            .push_bind(os)
            .push_bind(device)
            .push_bind(traffic_source)
            .push_bind(total);
    });
    rollups.push(
        " ON CONFLICT(day, host, link_id, kind, visit_class, browser, os, device, traffic_source)
          DO UPDATE SET total = total + excluded.total",
    );
    rollups.build().execute(&mut *transaction).await?;

    let paused = shared.storage_low.load(Ordering::Relaxed);
    let details: Vec<_> = current
        .into_iter()
        .filter(|event| event.kind.keeps_detail())
        .filter(|event| {
            let kept = !paused && budget.take(event.occurred_at, event.client_key);
            skipped += u64::from(!kept);
            kept
        })
        .collect();
    if !details.is_empty() {
        let mut rows = QueryBuilder::<Sqlite>::new(
            "INSERT INTO analytics_events (occurred_at, link_id, host, kind, visit_class, source,
                                           referrer, browser, os, device, traffic_source) ",
        );
        rows.push_values(details, |mut values, event| {
            values
                .push_bind(event.occurred_at)
                .push_bind(event.link_id)
                .push_bind(event.host.as_str())
                .push_bind(event.kind.as_str())
                .push_bind(event.client.visit_class)
                .push_bind(event.client.source)
                .push_bind(event.referrer.as_deref())
                .push_bind(event.client.browser)
                .push_bind(event.client.os)
                .push_bind(event.client.device)
                .push_bind(event.client.traffic_source);
        });
        rows.build().execute(&mut *transaction).await?;
    }
    transaction.commit().await?;
    if skipped > 0 {
        shared.detail_skipped.fetch_add(skipped, Ordering::Relaxed);
    }
    Ok(())
}

/// Aborts the task when the owner is dropped, for example when shutdown aborts the writer.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Rechecks free space on the data filesystem until `stop` is set. Below the low-storage
/// threshold of diagnostics, detail rows pause and daily totals continue.
async fn run_storage_check(
    pool: SqlitePool,
    directory: Option<PathBuf>,
    shared: Arc<Shared>,
    mut stop: watch::Receiver<bool>,
) {
    let Some(directory) = directory else {
        return;
    };
    let mut timer = time::interval(STORAGE_CHECK_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = timer.tick() => {}
        }
        supervisor::run_started();
        let reading = storage_is_low(&pool, &directory).await;
        supervisor::run_finished(Some(STORAGE_CHECK_INTERVAL));
        let Some(low) = reading else {
            continue;
        };
        let was_low = shared.storage_low.swap(low, Ordering::Relaxed);
        if low && !was_low {
            tracing::warn!("free storage is low; visit details are paused, daily totals continue");
        } else if was_low && !low {
            tracing::info!("free storage recovered; visit details resume");
        }
    }
}

/// Whether the data filesystem is below the low-storage threshold, or None if unknown.
async fn storage_is_low(pool: &SqlitePool, directory: &std::path::Path) -> Option<bool> {
    let database_bytes: i64 = sqlx::query_scalar(
        "SELECT (SELECT page_count FROM pragma_page_count()) *
                (SELECT page_size FROM pragma_page_size())",
    )
    .fetch_one(pool)
    .await
    .ok()?;
    let directory = directory.to_owned();
    let storage = tokio::task::spawn_blocking(move || {
        resources::storage(
            &directory,
            u64::try_from(database_bytes).unwrap_or_default(),
        )
    })
    .await
    .ok()?;
    match storage.status {
        StorageStatus::Low => Some(true),
        StorageStatus::Healthy => Some(false),
        StorageStatus::Unavailable => None,
    }
}

#[derive(Clone, Copy)]
struct RetentionTiming {
    interval: Duration,
    backlog_pause: Duration,
    run_budget: Duration,
}

impl RetentionTiming {
    const DEFAULT: Self = Self {
        interval: RETENTION_INTERVAL,
        backlog_pause: RETENTION_BACKLOG_PAUSE,
        run_budget: RETENTION_RUN_BUDGET,
    };
}

/// Applies analytics and link history retention at startup and then hourly until `stop` is set.
/// A run that ends with expired rows left is followed by the next one after a short pause, until
/// the backlog is gone.
async fn run_retention(
    pool: SqlitePool,
    shared: Arc<Shared>,
    timing: RetentionTiming,
    mut stop: watch::Receiver<bool>,
) {
    let mut next = Instant::now();
    loop {
        supervisor::waiting(Some(next.saturating_duration_since(Instant::now())));
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            () = time::sleep_until(next) => {}
        }
        supervisor::run_started();
        let stopped = || *stop.borrow();
        let deadline = Instant::now() + timing.run_budget;
        let mut failed = false;
        let analytics = prune(&pool, deadline, &stopped).await.unwrap_or_else(|_| {
            tracing::warn!("analytics retention failed");
            failed = true;
            true
        });
        if stopped() {
            return;
        }
        let links = history::prune(&pool, deadline, &stopped)
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("link history retention failed");
                failed = true;
                true
            });
        let behind = !(analytics && links);
        if behind && !shared.retention_behind.load(Ordering::Relaxed) {
            tracing::info!("retention has a backlog and continues after a short pause");
        }
        shared.retention_behind.store(behind, Ordering::Relaxed);
        let pause = if behind {
            timing.backlog_pause
        } else {
            timing.interval
        };
        if failed {
            supervisor::run_failed(Some(pause));
        } else {
            supervisor::run_finished(Some(pause));
        }
        next = Instant::now() + pause;
    }
}

/// Deletes expired detail rows and daily totals in short single-statement transactions of at
/// most `PRUNE_BATCH_SIZE` rows each, pausing between chunks, until no expired rows are left,
/// `deadline` passes, or `stopped` returns true. At least one chunk runs. Returns whether the
/// backlog is cleared.
async fn prune(
    pool: &SqlitePool,
    deadline: Instant,
    stopped: impl Fn() -> bool,
) -> Result<bool, sqlx::Error> {
    loop {
        let expired_details = sqlx::query(
            "DELETE FROM analytics_events WHERE id IN (
                SELECT id FROM analytics_events
                WHERE occurred_at < unixepoch() - 86400 * (
                    SELECT detail_days FROM analytics_settings WHERE id = 1
                )
                ORDER BY occurred_at, id LIMIT ?
             )",
        )
        .bind(PRUNE_BATCH_SIZE as i64)
        .execute(pool)
        .await?
        .rows_affected();
        let expired_rollups = sqlx::query(
            "DELETE FROM analytics_daily
             WHERE (day, host, link_id, kind, visit_class, browser, os, device, traffic_source) IN (
                SELECT day, host, link_id, kind, visit_class, browser, os, device, traffic_source
                FROM analytics_daily
                WHERE day < unixepoch() / 86400 + 1 - (
                    SELECT aggregate_days FROM analytics_settings WHERE id = 1
                )
                ORDER BY day, host, link_id, kind, visit_class, browser, os, device, traffic_source
                LIMIT ?
             )",
        )
        .bind(PRUNE_BATCH_SIZE as i64)
        .execute(pool)
        .await?
        .rows_affected();
        if expired_details < PRUNE_BATCH_SIZE && expired_rollups < PRUNE_BATCH_SIZE {
            return Ok(true);
        }
        if stopped() || Instant::now() >= deadline {
            return Ok(false);
        }
        time::sleep(PRUNE_PAUSE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_database;

    const HOST: &str = "go.example";
    const CLIENT: ClientKey = ClientKey::Unattributable;

    async fn database() -> (tempfile::TempDir, SqlitePool) {
        let directory = tempfile::tempdir().unwrap();
        let pool = open_database(&directory.path().join("analytics.sqlite"))
            .await
            .unwrap();
        (directory, pool)
    }

    fn request_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::USER_AGENT,
            axum::http::HeaderValue::from_static("Mozilla/5.0 Chrome/140.1 Safari/537.36"),
        );
        headers.insert(
            header::REFERER,
            axum::http::HeaderValue::from_static(
                "https://REFERRER.example:8443/synthetic-path?tag=sample#fragment",
            ),
        );
        headers
    }

    fn unlimited() -> DetailBudget {
        DetailBudget::new(u64::MAX, u64::MAX)
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[tokio::test]
    async fn worker_drains_sanitized_events_and_groups_outcomes() {
        let (_directory, pool) = database().await;
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        let mut headers = request_headers();
        analytics.record(HOST, None, Kind::Blocked, &headers, CLIENT);
        analytics.record(HOST, None, Kind::Blocked, &headers, CLIENT);
        // Unmatched requests count in the daily totals only.
        analytics.record(HOST, None, Kind::Missing, &headers, CLIENT);
        analytics.record(HOST, None, Kind::RootMissing, &headers, CLIENT);
        headers.insert("dnt", axum::http::HeaderValue::from_static("1"));
        analytics.record(HOST, None, Kind::Blocked, &headers, CLIENT);
        // Global Privacy Control counts like Do Not Track.
        headers.remove("dnt");
        headers.insert("sec-gpc", axum::http::HeaderValue::from_static("1"));
        analytics.record(HOST, None, Kind::Blocked, &headers, CLIENT);

        drop(analytics);
        worker.await.unwrap();

        let details = sqlx::query_as::<_, (String, String, String, Option<String>)>(
            "SELECT host, visit_class, source, referrer FROM analytics_events ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            details,
            vec![
                (
                    HOST.to_owned(),
                    "human".to_owned(),
                    "chrome".to_owned(),
                    Some("referrer.example".to_owned())
                );
                2
            ]
        );
        let totals = sqlx::query_as::<_, (i64, String, i64)>(
            "SELECT link_id, kind, total FROM analytics_daily ORDER BY kind",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            totals,
            [
                (0, "blocked".to_owned(), 2),
                (0, "missing".to_owned(), 1),
                (0, "root_missing".to_owned(), 1)
            ]
        );
    }

    #[tokio::test]
    async fn clearing_analytics_invalidates_events_already_captured() {
        let (_directory, pool) = database().await;
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        let before_clear = analytics.shared.snapshot();
        let old = capture(before_clear, HOST, None, Kind::Blocked, &request_headers()).unwrap();
        write_batch(
            &pool,
            &analytics.shared,
            &mut unlimited(),
            std::slice::from_ref(&old),
        )
        .await
        .unwrap();

        analytics.clear().await.unwrap();
        write_batch(&pool, &analytics.shared, &mut unlimited(), &[old])
            .await
            .unwrap();
        let (details, daily) = sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM analytics_events), (SELECT count(*) FROM analytics_daily)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((details, daily), (0, 0));

        analytics.record(HOST, None, Kind::Blocked, &request_headers(), CLIENT);
        drop(analytics);
        worker.await.unwrap();

        let status: String = sqlx::query_scalar("SELECT kind FROM analytics_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "blocked");
    }

    #[tokio::test]
    async fn the_writer_rechecks_link_privacy_and_database_settings() {
        let (_directory, pool) = database().await;
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO links (host, slug, target, analytics_enabled)
             VALUES (?, 'opted-out', 'https://destination.example', 0) RETURNING id",
        )
        .bind(HOST)
        .fetch_one(&pool)
        .await
        .unwrap();
        let event = capture(
            analytics.shared.snapshot(),
            HOST,
            Some(id),
            Kind::Redirect,
            &request_headers(),
        )
        .unwrap();
        write_batch(&pool, &analytics.shared, &mut unlimited(), &[event])
            .await
            .unwrap();

        let mut settings = analytics.settings();
        settings.referrers = false;
        settings.classify = false;
        settings.honor_dnt = false;
        assert_eq!(analytics.save_settings(settings).await.unwrap(), settings);
        let mut headers = request_headers();
        headers.insert("dnt", axum::http::HeaderValue::from_static("1"));
        analytics.record(HOST, None, Kind::Blocked, &headers, CLIENT);
        drop(analytics);
        worker.await.unwrap();

        let details = sqlx::query_as::<_, (String, String, String, Option<String>)>(
            "SELECT kind, visit_class, source, referrer FROM analytics_events",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            details,
            [(
                "blocked".to_owned(),
                "unknown".to_owned(),
                "unknown".to_owned(),
                None,
            )]
        );
    }

    /// Events waiting in the coalesced daily increments.
    fn coalesced(analytics: &Analytics) -> u64 {
        analytics
            .shared
            .coalesced
            .lock()
            .unwrap()
            .counts
            .values()
            .sum()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_flood_beyond_the_queue_keeps_daily_totals_exact() {
        let (_directory, pool) = database().await;
        let mut links = Vec::new();
        for slug in ["one", "two", "three"] {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO links (host, slug, target) VALUES (?, ?, 'https://destination.example')
                 RETURNING id",
            )
            .bind(HOST)
            .bind(slug)
            .fetch_one(&pool)
            .await
            .unwrap();
            links.push(id);
        }
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        let browser = request_headers();
        let mut bot = HeaderMap::new();
        bot.insert(
            header::USER_AGENT,
            axum::http::HeaderValue::from_static("synthetic-crawler bot"),
        );
        // The writer cannot run on this thread until the flood is over, so everything beyond
        // the queue would have been dropped before.
        let flood = 20 * QUEUE_CAPACITY as u64;
        for index in 0..flood {
            let headers = if index % 3 == 0 { &bot } else { &browser };
            match index % 4 {
                0 => analytics.record(HOST, None, Kind::Missing, headers, CLIENT),
                link => analytics.record(
                    HOST,
                    Some(links[link as usize - 1]),
                    Kind::Redirect,
                    headers,
                    CLIENT,
                ),
            }
        }
        let beyond_queue = flood - QUEUE_CAPACITY as u64;
        assert_eq!(coalesced(&analytics), beyond_queue);
        assert_eq!(
            analytics.dropped(),
            0,
            "{beyond_queue} events were coalesced"
        );
        let health = analytics.health();
        drop(analytics);
        worker.await.unwrap();

        let totals = sqlx::query_as::<_, (String, i64)>(
            "SELECT kind, SUM(total) FROM analytics_daily GROUP BY kind ORDER BY kind",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let flood = i64::try_from(flood).unwrap();
        assert_eq!(
            totals,
            [
                ("missing".to_owned(), flood / 4),
                ("redirect".to_owned(), flood - flood / 4)
            ]
        );
        let per_link = sqlx::query_scalar::<_, i64>(
            "SELECT SUM(total) FROM analytics_daily WHERE kind = 'redirect'
             GROUP BY link_id ORDER BY link_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(per_link, [flood / 4; 3]);
        // Coalesced redirects store no detail row and count as skipped.
        let details: i64 = sqlx::query_scalar("SELECT count(*) FROM analytics_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        let recorded = health.read();
        assert_eq!(recorded.dropped, 0);
        assert_eq!(
            i64::try_from(recorded.detail_skipped).unwrap() + details,
            flood - flood / 4
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_full_queue_and_a_full_coalescing_table_count_drops_without_waiting() {
        let (_directory, pool) = database().await;
        let (analytics, worker) = Analytics::start(pool).await.unwrap();
        let headers = HeaderMap::new();
        for _ in 0..QUEUE_CAPACITY {
            analytics.record(HOST, None, Kind::Missing, &headers, CLIENT);
        }
        // Each link ID is a new daily-total key.
        for id in 0..MAX_COALESCED_KEYS as i64 {
            analytics.record(HOST, Some(id), Kind::Redirect, &headers, CLIENT);
        }
        assert_eq!(analytics.dropped(), 0);
        analytics.record(HOST, Some(-1), Kind::Redirect, &headers, CLIENT);
        assert_eq!(analytics.dropped(), 1);
        // A key that is already coalesced still counts.
        analytics.record(HOST, Some(0), Kind::Redirect, &headers, CLIENT);
        assert_eq!(analytics.dropped(), 1);
        assert_eq!(coalesced(&analytics), MAX_COALESCED_KEYS as u64 + 1);

        drop(analytics);
        worker.await.unwrap();
    }

    async fn daily_total(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COALESCE(SUM(total), 0) FROM analytics_daily")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Waits for a condition with a generous deadline, so a loaded test host does not fail it.
    async fn wait_until(mut done: impl AsyncFnMut() -> bool) {
        let started = Instant::now();
        while !done().await {
            assert!(started.elapsed() < Duration::from_secs(60), "timed out");
            time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn a_writer_restarted_after_a_panic_keeps_the_queued_events() {
        let (_directory, pool) = database().await;
        let (analytics, jobs) = Analytics::prepare(pool.clone()).await.unwrap();
        let (stop, stopped) = watch::channel(false);
        let supervisor = supervisor::Supervisor::new(stopped.clone(), None)
            .with_first_delay(Duration::from_millis(50));
        let heartbeats = supervisor.jobs();
        let writer = supervisor.supervise("analytics_writer", Duration::from_secs(60), {
            let jobs = jobs.clone();
            move || jobs.writer(stopped.clone())
        });
        analytics
            .shared
            .panic_next_write
            .store(true, Ordering::Relaxed);
        for _ in 0..5 {
            analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        }
        wait_until(async || heartbeats.read()[0].restarts == 1).await;
        // Events queued while the writer restarts are written by the next run.
        for _ in 0..7 {
            analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        }
        wait_until(async || daily_total(&pool).await == 7).await;
        // The batch that was being written when the writer panicked is counted as lost.
        assert_eq!(analytics.dropped(), 5);
        let status = heartbeats.read().remove(0);
        assert_eq!(status.last_error, Some(supervisor::JobError::Panicked));
        assert!(status.last_finished_at.is_some());
        stop.send_replace(true);
        time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the writer stops")
            .unwrap();
    }

    #[tokio::test]
    async fn a_writer_panic_counts_the_coalesced_increments_it_was_writing() {
        let (_directory, pool) = database().await;
        let (analytics, jobs) = Analytics::prepare(pool.clone()).await.unwrap();
        // Fill the queue first, so most events wait as coalesced increments.
        let recorded = 3 * QUEUE_CAPACITY as u64;
        for _ in 0..recorded {
            analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        }
        assert!(coalesced(&analytics) > 0);
        analytics
            .shared
            .panic_next_write
            .store(true, Ordering::Relaxed);
        let (stop, stopped) = watch::channel(false);
        let supervisor = supervisor::Supervisor::new(stopped.clone(), None)
            .with_first_delay(Duration::from_millis(50));
        let heartbeats = supervisor.jobs();
        let writer = supervisor.supervise("analytics_writer", Duration::from_secs(60), {
            let jobs = jobs.clone();
            move || jobs.writer(stopped.clone())
        });
        wait_until(async || heartbeats.read()[0].restarts == 1).await;
        // Every event is either written or counted as dropped, the coalesced ones included.
        wait_until(async || daily_total(&pool).await as u64 + analytics.dropped() == recorded)
            .await;
        assert!(analytics.dropped() > BATCH_SIZE as u64);
        assert_eq!(
            analytics.shared.failed.load(Ordering::Relaxed),
            analytics.dropped()
        );
        stop.send_replace(true);
        time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the writer stops")
            .unwrap();
        assert_eq!(
            jobs.finish(0).await,
            Finished {
                restarting: false,
                lost: analytics.dropped()
            }
        );
        assert_eq!(
            daily_total(&pool).await as u64 + analytics.dropped(),
            recorded
        );
    }

    #[tokio::test]
    async fn a_stop_while_the_writer_waits_to_restart_still_writes_the_queue() {
        let (_directory, pool) = database().await;
        let (analytics, jobs) = Analytics::prepare(pool.clone()).await.unwrap();
        let (stop, stopped) = watch::channel(false);
        // The restart pause outlasts the test.
        let supervisor = supervisor::Supervisor::new(stopped.clone(), None)
            .with_first_delay(Duration::from_secs(300));
        let heartbeats = supervisor.jobs();
        let writer = supervisor.supervise("analytics_writer", Duration::from_secs(60), {
            let jobs = jobs.clone();
            move || jobs.writer(stopped.clone())
        });
        analytics
            .shared
            .panic_next_write
            .store(true, Ordering::Relaxed);
        for _ in 0..5 {
            analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        }
        wait_until(async || heartbeats.read()[0].restarts == 1).await;
        // Events queued during the pause, some of them beyond the queue.
        let queued = QUEUE_CAPACITY as i64 + 100;
        for _ in 0..queued {
            analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        }
        let failures = jobs.write_failures();
        stop.send_replace(true);
        time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the supervisor stops during the pause")
            .unwrap();
        assert_eq!(daily_total(&pool).await, 0);
        let finished = time::timeout(Duration::from_secs(5), jobs.finish(failures))
            .await
            .expect("the last pass finishes");
        // The batch of the failed run is counted, and everything queued since is written.
        assert_eq!(
            finished,
            Finished {
                restarting: true,
                lost: 5
            }
        );
        assert_eq!(daily_total(&pool).await, queued);
        assert_eq!(analytics.dropped(), 5);
        // The queue is closed: later events count as dropped.
        analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        assert_eq!(analytics.dropped(), 6);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_writer_stops_on_its_signal_while_handles_remain() {
        let (_directory, pool) = database().await;
        let (analytics, jobs) = Analytics::prepare(pool.clone()).await.unwrap();
        let (stop, stopped) = watch::channel(false);
        let writer = tokio::spawn(jobs.writer(stopped));
        // More than the queue holds, so some events wait as coalesced increments.
        let queued = 2 * QUEUE_CAPACITY as i64;
        for _ in 0..queued {
            analytics.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        }
        // A lingering connection still holds a handle, so the queue never closes by itself.
        let lingering = analytics.clone();
        stop.send_replace(true);
        time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the writer drains and stops")
            .unwrap();
        assert_eq!(daily_total(&pool).await, queued);
        assert_eq!(lingering.dropped(), 0);
        // The writer drained the queue itself, so the last pass at shutdown has nothing left.
        assert_eq!(
            jobs.finish(0).await,
            Finished {
                restarting: false,
                lost: 0
            }
        );
        assert_eq!(daily_total(&pool).await, queued);
        // Later events are refused and counted.
        lingering.record(HOST, None, Kind::Missing, &HeaderMap::new(), CLIENT);
        assert_eq!(lingering.dropped(), 1);
        assert_eq!(daily_total(&pool).await, queued);
    }

    async fn stored(pool: &SqlitePool) -> (i64, Vec<(String, i64)>) {
        let details = sqlx::query_scalar("SELECT count(*) FROM analytics_events")
            .fetch_one(pool)
            .await
            .unwrap();
        let totals = sqlx::query_as(
            "SELECT kind, SUM(total) FROM analytics_daily GROUP BY kind ORDER BY kind",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        (details, totals)
    }

    #[tokio::test]
    async fn the_detail_budget_caps_rows_while_daily_totals_stay_exact() {
        let (_directory, pool) = database().await;
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        let snapshot = analytics.shared.snapshot();
        let headers = request_headers();
        let mut events: Vec<_> = (0..40)
            .map(|_| capture(snapshot, HOST, None, Kind::Blocked, &headers).unwrap())
            .chain((0..40).map(|_| capture(snapshot, HOST, None, Kind::Missing, &headers).unwrap()))
            .collect();
        // Pin the events to one UTC minute, so the minute budget applies to all of them.
        for event in &mut events {
            event.occurred_at = event.occurred_at / 60 * 60;
        }
        let mut budget = DetailBudget::new(10, 15);
        write_batch(&pool, &analytics.shared, &mut budget, &events)
            .await
            .unwrap();
        assert_eq!(
            stored(&pool).await,
            (
                10,
                vec![("blocked".to_owned(), 40), ("missing".to_owned(), 40)]
            )
        );
        assert_eq!(analytics.detail_skipped(), 30);

        // The next minute has a fresh minute budget, but the day budget still applies.
        for event in &mut events {
            event.occurred_at += 60;
        }
        write_batch(&pool, &analytics.shared, &mut budget, &events)
            .await
            .unwrap();
        assert_eq!(stored(&pool).await.0, 15);
        assert_eq!(analytics.detail_skipped(), 30 + 35);
        assert_eq!(analytics.health().read().detail_skipped, 65);
        drop(analytics);
        worker.await.unwrap();
    }

    #[test]
    fn the_detail_budget_resets_per_minute_and_per_day() {
        let mut budget = DetailBudget::new(2, 3);
        let day = 20_000 * 86_400;
        assert!(budget.take(day, 0));
        assert!(budget.take(day + 59, 0));
        assert!(!budget.take(day + 59, 0));
        assert!(budget.take(day + 60, 0));
        // The day is used up, so the next minute stays closed until the next day.
        assert!(!budget.take(day + 120, 0));
        // A late event counts against the current window.
        assert!(!budget.take(day - 1, 0));
        assert!(budget.take(day + 86_400, 0));
    }

    #[test]
    fn the_detail_budget_starts_over_after_the_clock_is_set_back() {
        let mut budget = DetailBudget::new(2, 2);
        let later = 20_000 * 86_400 + 3_600;
        assert!(budget.take(later, 0));
        assert!(budget.take(later, 0));
        assert!(!budget.take(later, 0));
        // Slightly late events stay in the current window.
        assert!(!budget.take(later - 30 * 60, 0));
        // A clock set back by a day is a new window, not a full one in the future.
        assert!(budget.take(later - 86_400, 0));
        assert!(budget.take(later - 86_400, 0));
        assert!(!budget.take(later - 86_400, 0));
    }

    #[test]
    fn one_client_network_takes_at_most_half_of_a_minute_while_others_still_record() {
        let mut budget =
            DetailBudget::new(DETAIL_ROWS_PER_MINUTE, DETAIL_ROWS_PER_DAY).with_client_shares();
        let minute = 20_000 * 86_400 + 600;
        let flooding = (0..1_000).filter(|_| budget.take(minute, 1)).count() as u64;
        assert_eq!(flooding, DETAIL_ROWS_PER_MINUTE / 2);
        // Other networks still get detail rows in the same minute, up to the global budget.
        let others = (2..1_000)
            .filter(|client| budget.take(minute + 30, *client))
            .count() as u64;
        assert_eq!(others, DETAIL_ROWS_PER_MINUTE / 2);
        assert!(!budget.take(minute + 59, 1_000));
        // The next minute starts the shares over.
        assert!(budget.take(minute + 60, 1));
    }

    #[test]
    fn one_client_network_cannot_use_up_the_day() {
        let mut budget = DetailBudget::new(1_000_000, 1_000).with_client_shares();
        let day = 20_000 * 86_400;
        let flooding = (0..5_000)
            .filter(|index| budget.take(day + index / 100 * 60, 7))
            .count();
        assert_eq!(flooding, 500);
        let others = (0..5_000)
            .filter(|index| budget.take(day + 3_600, 100 + index))
            .count();
        assert_eq!(others, 500);
        // A small budget alone gives a client the whole window before shares matter.
        let mut small = DetailBudget::new(2, 3);
        assert!(small.take(day, 7) && small.take(day, 7));
    }

    #[test]
    fn many_client_networks_are_needed_to_use_up_a_window() {
        let minute = 20_000 * 86_400 + 600;
        let flood = |budget: &mut DetailBudget, at: i64, client: u64| {
            (0..DETAIL_ROWS_PER_DAY)
                .take_while(|_| budget.take(at, client))
                .count()
        };
        // One network after the other is the worst order: the first takes the open half, and
        // each further network only its own share. Sixteen networks leave room for others.
        let mut budget =
            DetailBudget::new(DETAIL_ROWS_PER_MINUTE, DETAIL_ROWS_PER_DAY).with_client_shares();
        let taken: Vec<usize> = (1..=16)
            .map(|client| flood(&mut budget, minute, client))
            .collect();
        assert_eq!(taken[0] as u64, DETAIL_ROWS_PER_MINUTE / 2);
        assert!(
            taken[1..]
                .iter()
                .all(|rows| *rows as u64 == DETAIL_ROWS_PER_MINUTE / 32)
        );
        assert!(budget.take(minute + 59, 1_000), "{taken:?}");
        // Networks taking turns get no more.
        let mut budget =
            DetailBudget::new(DETAIL_ROWS_PER_MINUTE, DETAIL_ROWS_PER_DAY).with_client_shares();
        for _ in 0..DETAIL_ROWS_PER_MINUTE {
            for client in 1..=16 {
                budget.take(minute, client);
            }
        }
        assert!(budget.take(minute + 59, 1_000));
        // The same holds for the day.
        let day = minute - 600;
        let mut budget = DetailBudget::new(u64::MAX, DETAIL_ROWS_PER_DAY).with_client_shares();
        for client in 1..=16 {
            flood(&mut budget, day, client);
        }
        assert!(budget.take(day + 3_600, 1_000));
        // Enough networks still use up the window, so the budget stays a bound.
        let mut budget =
            DetailBudget::new(DETAIL_ROWS_PER_MINUTE, DETAIL_ROWS_PER_DAY).with_client_shares();
        let total: usize = (1..=18)
            .map(|client| flood(&mut budget, minute, client))
            .sum();
        assert_eq!(total as u64, DETAIL_ROWS_PER_MINUTE);
        assert!(!budget.take(minute + 59, 1_000));
    }

    #[test]
    fn client_shares_are_bounded_in_memory() {
        let mut budget = DetailBudget::new(u64::MAX, DETAIL_ROWS_PER_DAY).with_client_shares();
        let day = 20_000 * 86_400;
        // A heavy network keeps its count when the table is pruned.
        for _ in 0..200 {
            budget.take(day, 1);
        }
        for client in 2..3 * MAX_TRACKED_CLIENTS as u64 {
            assert!(budget.take(day + 1, client));
        }
        let shares = budget.shares.as_ref().unwrap();
        assert!(shares.clients.len() <= MAX_TRACKED_CLIENTS);
        assert_eq!(shares.clients[&1].day_used, 200);
    }

    #[test]
    fn client_networks_share_one_key_per_ipv4_24_and_ipv6_48() {
        let shared = Shared::new(Snapshot {
            settings: Settings {
                enabled: true,
                referrers: true,
                classify: true,
                honor_dnt: true,
                detail_days: 30,
                aggregate_days: 365,
            },
            generation: 0,
        });
        let key = |address: &str| shared.client_key(ClientKey::address(address.parse().unwrap()));
        assert_eq!(key("198.51.100.7"), key("198.51.100.250"));
        assert_ne!(key("198.51.100.7"), key("198.51.101.7"));
        assert_eq!(key("2001:db8:1::1"), key("2001:db8:1:ffff::2"));
        assert_ne!(key("2001:db8:1::1"), key("2001:db8:2::1"));
        assert_eq!(
            shared.client_key(ClientKey::Unattributable),
            shared.client_key(ClientKey::Unattributable)
        );
    }

    #[tokio::test]
    async fn the_budget_continues_from_rows_already_stored_today() {
        let (_directory, pool) = database().await;
        sqlx::raw_sql(
            "INSERT INTO analytics_events (occurred_at, host, kind, visit_class, source)
                 VALUES (unixepoch(), 'go.example', 'blocked', 'unknown', 'unknown'),
                        (unixepoch(), 'go.example', 'blocked', 'unknown', 'unknown'),
                        (unixepoch() - 2 * 86400, 'go.example', 'blocked', 'unknown', 'unknown');",
        )
        .execute(&pool)
        .await
        .unwrap();
        let budget = DetailBudget::resume(&pool).await;
        assert_eq!(budget.day_used, 2);
        assert!(budget.minute_used <= 2);
        assert_eq!(
            (budget.per_minute, budget.per_day),
            (DETAIL_ROWS_PER_MINUTE, DETAIL_ROWS_PER_DAY)
        );
        assert!(
            budget.shares.is_some(),
            "the running budget has client shares"
        );
    }

    #[tokio::test]
    async fn low_storage_pauses_detail_rows_and_keeps_daily_totals() {
        let (_directory, pool) = database().await;
        // Without the background check, so only this test sets the storage reading.
        let shared = Arc::new(Shared::new(load_snapshot(&pool).await.unwrap()));
        let health = HealthReader(Arc::clone(&shared));
        let snapshot = shared.snapshot();
        let event = || capture(snapshot, HOST, None, Kind::Blocked, &request_headers()).unwrap();
        shared.storage_low.store(true, Ordering::Relaxed);
        assert!(health.read().detail_paused);
        let mut budget = unlimited();
        write_batch(&pool, &shared, &mut budget, &[event(), event()])
            .await
            .unwrap();
        assert_eq!(stored(&pool).await, (0, vec![("blocked".to_owned(), 2)]));
        assert_eq!(health.read().detail_skipped, 2);

        shared.storage_low.store(false, Ordering::Relaxed);
        write_batch(&pool, &shared, &mut budget, &[event()])
            .await
            .unwrap();
        assert_eq!(stored(&pool).await, (1, vec![("blocked".to_owned(), 3)]));
        assert!(!health.read().detail_paused);
    }

    #[tokio::test]
    async fn the_storage_check_uses_the_low_storage_threshold_of_diagnostics() {
        let (directory, pool) = database().await;
        assert_eq!(data_directory(&pool).as_deref(), Some(directory.path()));
        let healthy = storage_is_low(&pool, directory.path()).await;
        let expected = resources::storage(directory.path(), 0).status;
        // The test filesystem decides the reading; it must agree with diagnostics.
        match expected {
            StorageStatus::Low => assert_eq!(healthy, Some(true)),
            StorageStatus::Healthy => assert_eq!(healthy, Some(false)),
            StorageStatus::Unavailable => assert_eq!(healthy, None),
        }
        assert_eq!(
            resources::classify_storage(Some((1024, 1 << 40)), 0).status,
            StorageStatus::Low
        );
    }

    #[tokio::test]
    async fn shrinking_detail_retention_keeps_daily_counts_until_their_own_cutoff() {
        let (_directory, pool) = database().await;
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        drop(analytics);
        worker.await.unwrap();
        sqlx::raw_sql(
            "UPDATE analytics_settings SET detail_days = 1, aggregate_days = 10;
             INSERT INTO analytics_events (occurred_at, host, kind, visit_class, source)
                 VALUES (unixepoch() - 3 * 86400, 'go.example', 'missing', 'unknown', 'unknown');
             INSERT INTO analytics_daily (day, link_id, host, kind, visit_class, total)
                 VALUES (unixepoch() / 86400 - 3, 0, 'go.example', 'missing', 'unknown', 2),
                        (unixepoch() / 86400 - 15, 0, 'go.example', 'missing', 'unknown', 3);",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(prune(&pool, later(), || false).await.unwrap());

        let details: i64 = sqlx::query_scalar("SELECT count(*) FROM analytics_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        let totals: Vec<i64> = sqlx::query_scalar("SELECT total FROM analytics_daily")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(details, 0);
        assert_eq!(totals, [2]);
    }

    async fn seed_expired_events(pool: &SqlitePool, count: i64) {
        sqlx::query("UPDATE analytics_settings SET detail_days = 1 WHERE id = 1")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
             INSERT INTO analytics_events (occurred_at, host, kind, visit_class, source)
             SELECT unixepoch() - 3 * 86400, 'go.example', 'missing', 'unknown', 'unknown' FROM n",
        )
        .bind(count)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn expired_events(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM analytics_events WHERE occurred_at < unixepoch() - 86400",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn fresh_events(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM analytics_events WHERE occurred_at >= unixepoch() - 3600",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn retention_runs_in_bounded_chunks_until_the_backlog_is_gone() {
        let (_directory, pool) = database().await;
        let chunk = PRUNE_BATCH_SIZE as i64;
        seed_expired_events(&pool, 100_000).await;
        // A spent budget still deletes one chunk and reports the remaining backlog.
        assert!(!prune(&pool, Instant::now(), || false).await.unwrap());
        assert_eq!(expired_events(&pool).await, 100_000 - chunk);
        // The stop request is checked after each chunk.
        let checks = std::sync::atomic::AtomicUsize::new(0);
        assert!(
            !prune(&pool, later(), || checks.fetch_add(1, Ordering::Relaxed)
                >= 1)
            .await
            .unwrap()
        );
        assert_eq!(expired_events(&pool).await, 100_000 - 3 * chunk);
        // With time left, one run removes the whole backlog, far beyond the former hourly cap.
        assert!(prune(&pool, later(), || false).await.unwrap());
        assert_eq!(expired_events(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_run_that_hits_its_budget_resumes_after_the_backlog_pause() {
        let (_directory, pool) = database().await;
        seed_expired_events(&pool, 4 * PRUNE_BATCH_SIZE as i64 + 10).await;
        let shared = Arc::new(Shared::new(load_snapshot(&pool).await.unwrap()));
        let (stop, stopped) = watch::channel(false);
        // Each run deletes one chunk; the next run follows after the short pause, not the hour.
        let timing = RetentionTiming {
            interval: Duration::from_secs(3600),
            backlog_pause: Duration::from_millis(20),
            run_budget: Duration::ZERO,
        };
        let task = tokio::spawn(run_retention(
            pool.clone(),
            Arc::clone(&shared),
            timing,
            stopped,
        ));
        let started = Instant::now();
        let mut saw_behind = false;
        while expired_events(&pool).await > 0 {
            saw_behind |= shared.retention_behind.load(Ordering::Relaxed);
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "retention did not catch up"
            );
            time::sleep(Duration::from_millis(2)).await;
        }
        assert!(saw_behind, "the backlog is reported while it lasts");
        while shared.retention_behind.load(Ordering::Relaxed) {
            assert!(started.elapsed() < Duration::from_secs(10));
            time::sleep(Duration::from_millis(2)).await;
        }
        stop.send_replace(true);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_writer_keeps_ingesting_while_retention_runs() {
        let (_directory, pool) = database().await;
        let backlog = 40 * PRUNE_BATCH_SIZE as i64;
        seed_expired_events(&pool, backlog).await;
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        // Wait until the startup retention run has begun deleting.
        let started = Instant::now();
        while expired_events(&pool).await == backlog {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "retention did not start"
            );
            time::sleep(Duration::from_millis(1)).await;
        }
        analytics.record(HOST, None, Kind::Blocked, &request_headers(), CLIENT);
        while fresh_events(&pool).await == 0 {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "event was not written"
            );
            time::sleep(Duration::from_millis(1)).await;
        }
        // The event was written while expired rows remained, so ingestion did not wait for the run.
        assert!(expired_events(&pool).await > 0);
        while expired_events(&pool).await > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "retention did not finish"
            );
            time::sleep(Duration::from_millis(5)).await;
        }
        drop(analytics);
        time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("writer and retention stop together")
            .unwrap();
        assert_eq!(fresh_events(&pool).await, 1);
    }

    #[tokio::test]
    async fn upgrade_keeps_existing_outcomes_and_reports_no_root_requests() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("upgrade.sqlite");
        let legacy = crate::store::open_database_at_version(&path, 19).await;
        sqlx::raw_sql(
            "INSERT INTO links (id, host, slug, target) VALUES (5, 'go.example', 'docs', 'https://example.test');
             INSERT INTO analytics_events (occurred_at, link_id, host, kind, visit_class, source, browser)
                 VALUES (unixepoch(), 5, 'go.example', 'redirect', 'human', 'firefox', 'firefox'),
                        (unixepoch(), NULL, 'go.example', 'missing', 'unknown', 'unknown', 'unknown'),
                        (unixepoch(), NULL, 'go.example', 'blocked', 'unknown', 'unknown', 'unknown'),
                        (unixepoch(), NULL, 'go.example', 'missing', 'unknown', 'unknown', 'unknown');
             DELETE FROM analytics_events WHERE id = 4;
             INSERT INTO analytics_daily (day, host, link_id, kind, visit_class, browser, total)
                 VALUES (unixepoch() / 86400, 'go.example', 5, 'redirect', 'human', 'firefox', 3),
                        (unixepoch() / 86400, 'go.example', 0, 'missing', 'unknown', 'unknown', 2),
                        (unixepoch() / 86400, 'go.example', 0, 'blocked', 'unknown', 'unknown', 1);",
        )
        .execute(&legacy)
        .await
        .unwrap();
        // Schema 19 cannot store the new categories.
        assert!(
            sqlx::query(
                "INSERT INTO analytics_daily (day, host, link_id, kind, visit_class, total)
                 VALUES (1, 'go.example', 0, 'root_missing', 'unknown', 1)"
            )
            .execute(&legacy)
            .await
            .is_err()
        );
        let totals = |pool: SqlitePool| async move {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT kind, SUM(total) FROM analytics_daily GROUP BY kind ORDER BY kind",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        };
        let before = totals(legacy.clone()).await;
        let events_before =
            sqlx::query_as::<_, (i64, String)>("SELECT id, kind FROM analytics_events ORDER BY id")
                .fetch_all(&legacy)
                .await
                .unwrap();
        legacy.close().await;

        let pool = open_database(&path).await.unwrap();
        assert_eq!(totals(pool.clone()).await, before);
        let events_after =
            sqlx::query_as::<_, (i64, String)>("SELECT id, kind FROM analytics_events ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(events_after, events_before);
        let (analytics, worker) = Analytics::start(pool.clone()).await.unwrap();
        let event = capture(
            analytics.shared.snapshot(),
            HOST,
            None,
            Kind::RootFallback,
            &request_headers(),
        )
        .unwrap();
        write_batch(&pool, &analytics.shared, &mut unlimited(), &[event])
            .await
            .unwrap();
        drop(analytics);
        worker.await.unwrap();
        // The deleted event ID is not reused after the table rebuild.
        let newest: i64 = sqlx::query_scalar("SELECT max(id) FROM analytics_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(newest, 5);
        // The link deletion trigger still removes the link's rollups after the rebuild.
        sqlx::query("DELETE FROM links WHERE id = 5")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            totals(pool.clone()).await,
            [
                ("blocked".to_owned(), 1),
                ("missing".to_owned(), 2),
                ("root_fallback".to_owned(), 1)
            ]
        );
        assert!(
            sqlx::query(
                "INSERT INTO analytics_daily (day, host, link_id, kind, visit_class, total)
                 VALUES (1, 'go.example', 7, 'root_fallback', 'unknown', 1)"
            )
            .execute(&pool)
            .await
            .is_err()
        );
    }

    #[test]
    fn captured_referrers_drop_ip_addresses_and_url_components() {
        let mut headers = request_headers();
        for (value, expected) in [
            (
                "https://Docs.Example:8080/path?tag=sample",
                Some("docs.example"),
            ),
            ("http://192.0.2.3/docs", None),
            ("http://[2001:db8::1]/docs", None),
            ("/no-origin", None),
            ("ftp://files.example/path", None),
        ] {
            headers.insert(header::REFERER, axum::http::HeaderValue::from_static(value));
            assert_eq!(referrer_host(&headers).as_deref(), expected);
        }
    }

    #[test]
    fn classification_keeps_coarse_categories_and_prefetch_takes_precedence() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::USER_AGENT,
            axum::http::HeaderValue::from_static(
                "Mozilla/5.0 (Linux; Android 14; Sample Device) Chrome/140.1 Mobile Safari/537.36",
            ),
        );
        let client = classify(&headers, "referral");
        assert_eq!(
            (
                client.browser,
                client.os,
                client.device,
                client.traffic_source
            ),
            ("chrome", "android", "mobile", "referral"),
        );

        headers.insert(
            "sec-purpose",
            axum::http::HeaderValue::from_static("prefetch;prerender"),
        );
        let client = classify(&headers, "referral");
        assert_eq!(
            (client.visit_class, client.traffic_source),
            ("bot", "preview"),
        );
        assert_eq!(
            (client.browser, client.os, client.device),
            ("unknown", "unknown", "unknown"),
        );
    }
}
