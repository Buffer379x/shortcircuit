//! Platform readings for authenticated diagnostics.
//!
//! Every reading reports its own availability. Process figures come from `/proc/self`, container
//! figures from the cgroup v2 files of the process's own cgroup, and storage from the filesystem
//! that holds the SQLite data. Storage and memory are read on request. CPU use needs two counter
//! readings, so one background sampler reads the counters every `CPU_SAMPLE_INTERVAL` and
//! diagnostics return the latest sample with its age.

use std::{
    path::Path,
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tokio::sync::watch;

/// The interval between two CPU samples, which is also the window of each sample after the first.
pub(crate) const CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(15);
/// The window of the first sample after startup.
const CPU_FIRST_WINDOW: Duration = Duration::from_secs(1);
/// A sample older than this is reported as unavailable, for example if the sampler stopped.
const CPU_STALE_AFTER: Duration = Duration::from_secs(60);
/// Storage is low below this many bytes, or below three times the database size if larger.
pub(crate) const MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;
const CGROUP: &str = "/sys/fs/cgroup";
const MAX_READ: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Availability {
    Measured,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageStatus {
    Healthy,
    Low,
    Unavailable,
}

/// Free and total space of the filesystem that contains the database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Storage {
    pub(crate) status: StorageStatus,
    /// Bytes available to the unprivileged service user.
    pub(crate) available_bytes: Option<u64>,
    pub(crate) total_bytes: Option<u64>,
    pub(crate) low_threshold_bytes: u64,
}

pub(crate) fn classify_storage(space: Option<(u64, u64)>, database_bytes: u64) -> Storage {
    let low_threshold_bytes = MIN_FREE_BYTES.max(database_bytes.saturating_mul(3));
    match space {
        Some((available, total)) => Storage {
            status: if available < low_threshold_bytes {
                StorageStatus::Low
            } else {
                StorageStatus::Healthy
            },
            available_bytes: Some(available),
            total_bytes: Some(total),
            low_threshold_bytes,
        },
        None => Storage {
            status: StorageStatus::Unavailable,
            available_bytes: None,
            total_bytes: None,
            low_threshold_bytes,
        },
    }
}

/// Reads the filesystem that holds `directory`. Blocking; call from a blocking task.
pub(crate) fn storage(directory: &Path, database_bytes: u64) -> Storage {
    classify_storage(filesystem_space(directory), database_bytes)
}

/// Free space that a backup, upload, or restore must leave on the data volume, for the live
/// database, its journal, and SQLite temporary files.
pub(crate) const RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes available to the service user on the filesystem that holds `path`, or `None` when the
/// filesystem cannot be read or reports an implausible size. `path` must exist.
pub(crate) fn available_bytes(path: &Path) -> Option<u64> {
    filesystem_space(path).map(|(available, _)| available)
}

/// Refuses work that writes about `needed` bytes on the filesystem that holds `path` when less
/// than that plus `RESERVE_BYTES` is available, so the live database never runs out of space
/// because of it. Unknown free space does not refuse, including a filesystem without a size such
/// as an unlimited tmpfs; the write itself then fails cleanly. The first unknown reading is
/// logged once, so an operator knows that the check is skipped.
pub(crate) fn ensure_space(path: &Path, needed: u64) -> std::io::Result<()> {
    static UNKNOWN: std::sync::Once = std::sync::Once::new();
    let available = available_bytes(path);
    if available.is_none() {
        UNKNOWN.call_once(|| {
            tracing::warn!(
                "the data volume reports no usable free space; free-space checks for backups, \
                 uploads, and restores are skipped"
            );
        });
    }
    match available {
        Some(available) if available < needed.saturating_add(RESERVE_BYTES) => {
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "not enough free space on the data volume for this operation",
            ))
        }
        _ => Ok(()),
    }
}

/// Whether `error` is a refusal from `ensure_space` or another full-volume error.
pub(crate) fn storage_full(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
}

/// The fields of a `statvfs` reading that free space depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reading {
    /// `f_blocks`: the size of the filesystem in fragments.
    pub(crate) blocks: u64,
    /// `f_bavail`: fragments available to an unprivileged user.
    pub(crate) available: u64,
    /// `f_frsize`: the fragment size in bytes.
    pub(crate) fragment: u64,
}

/// Available and total bytes of a reading, or `None` when the reading cannot describe a real
/// filesystem: no blocks (an unlimited tmpfs, some overlay, FUSE, and network filesystems), no
/// fragment size, more available than total blocks, or a size that overflows.
fn plausible(reading: Reading) -> Option<(u64, u64)> {
    if reading.blocks == 0 || reading.fragment == 0 || reading.available > reading.blocks {
        return None;
    }
    let available = reading.available.checked_mul(reading.fragment)?;
    let total = reading.blocks.checked_mul(reading.fragment)?;
    Some((available, total))
}

/// Free space reported for directories in tests, so a test can simulate a nearly full volume
/// without filling one, or a filesystem with an implausible reading. Each override applies to its
/// directory tree until it is dropped.
#[cfg(test)]
pub(crate) mod test_space {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use super::Reading;

    static LIMITS: Mutex<Vec<(PathBuf, Reading)>> = Mutex::new(Vec::new());

    pub(crate) struct Limit(PathBuf);

    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
    }

    /// A volume with `available` free bytes.
    pub(crate) fn limit(directory: &Path, available: u64) -> Limit {
        reading(
            directory,
            Reading {
                blocks: u64::MAX,
                available,
                fragment: 1,
            },
        )
    }

    /// A volume that returns this `statvfs` reading.
    pub(crate) fn reading(directory: &Path, reading: Reading) -> Limit {
        let directory = canonical(directory);
        LIMITS.lock().unwrap().push((directory.clone(), reading));
        Limit(directory)
    }

    impl Drop for Limit {
        fn drop(&mut self) {
            LIMITS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(directory, _)| *directory != self.0);
        }
    }

    /// The override for `path`; the most specific directory wins.
    pub(super) fn get(path: &Path) -> Option<Reading> {
        let path = canonical(path);
        LIMITS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(directory, _)| path.starts_with(directory))
            .max_by_key(|(directory, _)| directory.components().count())
            .map(|(_, reading)| *reading)
    }
}

/// Available and total bytes of the filesystem that holds `directory`, or `None` when it cannot
/// be read or its reading is implausible.
fn filesystem_space(directory: &Path) -> Option<(u64, u64)> {
    #[cfg(test)]
    if let Some(reading) = test_space::get(directory) {
        return plausible(reading);
    }
    plausible(read_filesystem(directory)?)
}

#[cfg(unix)]
fn read_filesystem(directory: &Path) -> Option<Reading> {
    let stat = rustix::fs::statvfs(directory).ok()?;
    Some(Reading {
        blocks: stat.f_blocks,
        available: stat.f_bavail,
        fragment: stat.f_frsize,
    })
}

#[cfg(not(unix))]
fn read_filesystem(_: &Path) -> Option<Reading> {
    None
}

/// CPU use over one sampling window as a percentage of one core.
/// Values above 100 mean that more than one core was busy.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Cpu {
    pub(crate) window_ms: u64,
    pub(crate) available_cores: Option<usize>,
    pub(crate) process: Availability,
    pub(crate) process_percent: Option<f64>,
    pub(crate) container: Availability,
    pub(crate) container_percent: Option<f64>,
    /// UTC Unix seconds when the sample window ended. None before the first sample.
    pub(crate) sampled_at: Option<u64>,
    /// Seconds since the sample window ended. None before the first sample.
    pub(crate) age_seconds: Option<u64>,
}

impl Cpu {
    fn unavailable() -> Self {
        Self {
            window_ms: 0,
            available_cores: available_cores(),
            process: Availability::Unavailable,
            process_percent: None,
            container: Availability::Unavailable,
            container_percent: None,
            sampled_at: None,
            age_seconds: None,
        }
    }
}

struct Sample {
    cpu: Cpu,
    taken: Instant,
}

/// The latest CPU sample, shared between the background sampler and diagnostics.
#[derive(Clone, Default)]
pub(crate) struct CpuSampler(Arc<RwLock<Option<Sample>>>);

impl CpuSampler {
    /// The latest sample with its age, or an unavailable reading before the first sample and
    /// after `CPU_STALE_AFTER` without a new one.
    pub(crate) fn latest(&self) -> Cpu {
        let latest = self.0.read().unwrap_or_else(PoisonError::into_inner);
        match latest.as_ref() {
            Some(sample) if sample.taken.elapsed() <= CPU_STALE_AFTER => Cpu {
                age_seconds: Some(sample.taken.elapsed().as_secs()),
                ..sample.cpu.clone()
            },
            _ => Cpu::unavailable(),
        }
    }

    /// Samples until `stop` is set: one small counter read per interval and nothing else.
    pub(crate) async fn run(self, stop: watch::Receiver<bool>) {
        self.run_with(CPU_FIRST_WINDOW, CPU_SAMPLE_INTERVAL, stop)
            .await;
    }

    async fn run_with(self, first: Duration, interval: Duration, mut stop: watch::Receiver<bool>) {
        let mut before = read_counters_blocking().await;
        let mut started = Instant::now();
        let mut window = first;
        loop {
            crate::supervisor::waiting(Some(window));
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => return,
                () = tokio::time::sleep(window) => {}
            }
            crate::supervisor::run_started();
            let after = read_counters_blocking().await;
            let taken = Instant::now();
            let mut cpu = compare(
                before,
                after,
                taken - started,
                ticks_per_second(),
                available_cores(),
            );
            cpu.sampled_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_secs());
            *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(Sample { cpu, taken });
            crate::supervisor::run_finished(Some(interval));
            before = after;
            started = taken;
            window = interval;
        }
    }
}

async fn read_counters_blocking() -> CpuCounters {
    tokio::task::spawn_blocking(read_counters)
        .await
        .unwrap_or(CpuCounters {
            process_ticks: None,
            container_usec: None,
        })
}

fn available_cores() -> Option<usize> {
    std::thread::available_parallelism().ok().map(usize::from)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuCounters {
    /// Process user and system time in clock ticks.
    process_ticks: Option<u64>,
    /// cgroup usage in microseconds.
    container_usec: Option<u64>,
}

fn read_counters() -> CpuCounters {
    CpuCounters {
        process_ticks: read_small("/proc/self/stat")
            .as_deref()
            .and_then(parse_process_ticks),
        container_usec: read_small(&format!("{CGROUP}/cpu.stat"))
            .as_deref()
            .and_then(parse_cgroup_usage),
    }
}

fn percent(delta: Option<u64>, unit_per_second: Option<u64>, elapsed: Duration) -> Option<f64> {
    let seconds = elapsed.as_secs_f64();
    let unit = unit_per_second.filter(|unit| *unit > 0)? as f64;
    let delta = delta? as f64;
    (seconds > 0.0).then(|| delta / unit / seconds * 100.0)
}

fn compare(
    before: CpuCounters,
    after: CpuCounters,
    elapsed: Duration,
    ticks_per_second: Option<u64>,
    available_cores: Option<usize>,
) -> Cpu {
    let delta = |start: Option<u64>, end: Option<u64>| end?.checked_sub(start?);
    let process_percent = percent(
        delta(before.process_ticks, after.process_ticks),
        ticks_per_second,
        elapsed,
    );
    let container_percent = percent(
        delta(before.container_usec, after.container_usec),
        Some(1_000_000),
        elapsed,
    );
    let availability = |value: Option<f64>| {
        if value.is_some() {
            Availability::Measured
        } else {
            Availability::Unavailable
        }
    };
    Cpu {
        window_ms: elapsed.as_millis() as u64,
        available_cores,
        process: availability(process_percent),
        process_percent: process_percent.map(round),
        container: availability(container_percent),
        container_percent: container_percent.map(round),
        sampled_at: None,
        age_seconds: None,
    }
}

fn round(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[cfg(target_os = "linux")]
fn ticks_per_second() -> Option<u64> {
    Some(rustix::param::clock_ticks_per_second())
}

#[cfg(not(target_os = "linux"))]
fn ticks_per_second() -> Option<u64> {
    None
}

/// Memory charged to the container's cgroup. This differs from the process resident set size
/// because it includes page cache and other processes in the same cgroup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ContainerMemory {
    pub(crate) status: Availability,
    pub(crate) current_bytes: Option<u64>,
    /// None when the cgroup has no limit or the limit is unavailable.
    pub(crate) limit_bytes: Option<u64>,
}

/// Blocking; call from a blocking task.
pub(crate) fn container_memory() -> ContainerMemory {
    memory_from(
        read_small(&format!("{CGROUP}/memory.current")).as_deref(),
        read_small(&format!("{CGROUP}/memory.max")).as_deref(),
    )
}

fn memory_from(current: Option<&str>, limit: Option<&str>) -> ContainerMemory {
    let current_bytes = current.and_then(|value| value.trim().parse().ok());
    let limit_bytes = limit
        .map(str::trim)
        .filter(|value| *value != "max")
        .and_then(|value| value.parse().ok());
    ContainerMemory {
        status: if current_bytes.is_some() {
            Availability::Measured
        } else {
            Availability::Unavailable
        },
        current_bytes,
        limit_bytes: current_bytes.and(limit_bytes),
    }
}

fn read_small(path: &str) -> Option<String> {
    use std::io::Read;
    let mut value = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_READ)
        .read_to_string(&mut value)
        .ok()?;
    Some(value)
}

/// Sums utime and stime (fields 14 and 15) of `/proc/self/stat`.
fn parse_process_ticks(stat: &str) -> Option<u64> {
    // The command name can contain spaces and parentheses, so start after the last ')'.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_ascii_whitespace().collect();
    let user: u64 = fields.get(11)?.parse().ok()?;
    let system: u64 = fields.get(12)?.parse().ok()?;
    user.checked_add(system)
}

fn parse_cgroup_usage(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn storage_reports_healthy_low_and_unavailable_states() {
        let healthy = classify_storage(Some((20 * GIB, 100 * GIB)), 10 * 1024 * 1024);
        assert_eq!(healthy.status, StorageStatus::Healthy);
        assert_eq!(healthy.available_bytes, Some(20 * GIB));
        assert_eq!(healthy.low_threshold_bytes, MIN_FREE_BYTES);

        let small_disk = classify_storage(Some((100 * 1024 * 1024, GIB)), 1024);
        assert_eq!(small_disk.status, StorageStatus::Low);

        // A large database raises the threshold to three copies.
        let large_database = classify_storage(Some((5 * GIB, 100 * GIB)), 2 * GIB);
        assert_eq!(large_database.low_threshold_bytes, 6 * GIB);
        assert_eq!(large_database.status, StorageStatus::Low);

        let unknown = classify_storage(None, 0);
        assert_eq!(unknown.status, StorageStatus::Unavailable);
        assert_eq!(unknown.available_bytes, None);
        assert_eq!(unknown.total_bytes, None);
    }

    #[test]
    fn implausible_filesystem_readings_count_as_unknown_space() {
        let reading = |blocks, available, fragment| Reading {
            blocks,
            available,
            fragment,
        };
        assert_eq!(
            plausible(reading(1000, 250, 4096)),
            Some((250 * 4096, 1000 * 4096))
        );
        // A full volume is a real reading.
        assert_eq!(plausible(reading(1000, 0, 4096)), Some((0, 1000 * 4096)));
        for implausible in [
            // An unlimited tmpfs and some overlay or FUSE filesystems report no blocks.
            reading(0, 0, 4096),
            reading(0, 10, 4096),
            reading(1000, 10, 0),
            reading(1000, 1001, 4096),
            reading(u64::MAX, 2, 4096),
        ] {
            assert_eq!(plausible(implausible), None, "{implausible:?}");
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        {
            let _unknown = test_space::reading(path, reading(0, 0, 4096));
            assert_eq!(available_bytes(path), None);
            assert_eq!(storage(path, 0).status, StorageStatus::Unavailable);
            // Unknown space never refuses, however much the work needs.
            ensure_space(path, u64::MAX).unwrap();
            ensure_space(path, 0).unwrap();
        }
        let _full = test_space::reading(path, reading(1000, 0, 4096));
        assert_eq!(available_bytes(path), Some(0));
        let refused = ensure_space(path, 0).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::StorageFull);
        assert!(storage_full(&refused));
    }

    #[cfg(unix)]
    #[test]
    fn the_data_directory_filesystem_can_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let reading = storage(directory.path(), 0);
        assert_ne!(reading.status, StorageStatus::Unavailable);
        assert!(reading.available_bytes <= reading.total_bytes);
        let missing = storage(&directory.path().join("missing"), 0);
        assert_eq!(missing.status, StorageStatus::Unavailable);
    }

    #[test]
    fn process_and_container_counters_parse_only_valid_values() {
        let stat = "42 (short (circuit) x) S 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 3 0";
        assert_eq!(parse_process_ticks(stat), Some(300));
        assert_eq!(parse_process_ticks("42 (truncated) S 1"), None);
        assert_eq!(parse_process_ticks("no parentheses"), None);
        assert_eq!(
            parse_cgroup_usage("usage_usec 1500000\nuser_usec 1000000\nsystem_usec 500000\n"),
            Some(1_500_000)
        );
        assert_eq!(parse_cgroup_usage("user_usec 1\n"), None);
    }

    #[test]
    fn cpu_percentages_are_labeled_per_scope() {
        let before = CpuCounters {
            process_ticks: Some(1000),
            container_usec: Some(5_000_000),
        };
        let after = CpuCounters {
            process_ticks: Some(1050),
            container_usec: Some(5_750_000),
        };
        let cpu = compare(before, after, Duration::from_secs(1), Some(100), Some(4));
        assert_eq!(cpu.process, Availability::Measured);
        assert_eq!(cpu.process_percent, Some(50.0));
        assert_eq!(cpu.container_percent, Some(75.0));
        assert_eq!(cpu.window_ms, 1000);
        assert_eq!(cpu.available_cores, Some(4));

        let unavailable = CpuCounters {
            process_ticks: None,
            container_usec: None,
        };
        let cpu = compare(
            unavailable,
            unavailable,
            Duration::from_millis(250),
            Some(100),
            None,
        );
        assert_eq!(cpu.process, Availability::Unavailable);
        assert_eq!(cpu.container, Availability::Unavailable);
        assert_eq!(cpu.process_percent, None);
        // A counter that moves backwards, for example after a cgroup change, is not reported.
        let reset = CpuCounters {
            process_ticks: Some(10),
            container_usec: Some(1),
        };
        assert_eq!(
            compare(before, reset, Duration::from_secs(1), Some(100), None).process_percent,
            None
        );
    }

    #[tokio::test]
    async fn the_sampler_publishes_dated_samples_and_stops_on_request() {
        let sampler = CpuSampler::default();
        let before = sampler.latest();
        assert_eq!(before.process, Availability::Unavailable);
        assert_eq!(before.container, Availability::Unavailable);
        assert_eq!((before.sampled_at, before.age_seconds), (None, None));
        assert_eq!(before.window_ms, 0);

        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(sampler.clone().run_with(
            Duration::from_millis(20),
            Duration::from_secs(3600),
            stopped,
        ));
        let started = Instant::now();
        while sampler.latest().sampled_at.is_none() {
            assert!(started.elapsed() < Duration::from_secs(5), "no sample");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let sample = sampler.latest();
        assert!(sample.window_ms >= 20);
        assert_eq!(sample.age_seconds, Some(0));
        assert_eq!(
            sample.process == Availability::Measured,
            sample.process_percent.is_some()
        );
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("sampler stops between samples")
            .unwrap();
    }

    #[test]
    fn stale_samples_are_reported_as_unavailable() {
        let sampler = CpuSampler::default();
        let measured = compare(
            CpuCounters {
                process_ticks: Some(0),
                container_usec: Some(0),
            },
            CpuCounters {
                process_ticks: Some(10),
                container_usec: Some(100_000),
            },
            Duration::from_secs(1),
            Some(100),
            Some(2),
        );
        let Some(taken) = Instant::now().checked_sub(CPU_STALE_AFTER + Duration::from_secs(1))
        else {
            return;
        };
        *sampler.0.write().unwrap() = Some(Sample {
            cpu: measured,
            taken,
        });
        let stale = sampler.latest();
        assert_eq!(stale.process, Availability::Unavailable);
        assert_eq!(stale.process_percent, None);
        assert_eq!(stale.age_seconds, None);
    }

    #[test]
    fn container_memory_distinguishes_missing_files_and_unlimited_cgroups() {
        let limited = memory_from(Some("104857600\n"), Some("536870912\n"));
        assert_eq!(limited.status, Availability::Measured);
        assert_eq!(limited.current_bytes, Some(104_857_600));
        assert_eq!(limited.limit_bytes, Some(536_870_912));
        let unlimited = memory_from(Some("1024"), Some("max\n"));
        assert_eq!(unlimited.limit_bytes, None);
        let missing = memory_from(None, Some("max"));
        assert_eq!(missing.status, Availability::Unavailable);
        assert_eq!(missing.limit_bytes, None);
    }
}
