//! Keeps background jobs running and reports their heartbeats.
//!
//! A job runs in its own task. If that task panics, the supervisor logs a JSON `error` event
//! that names the job, records a `job_failed` notification, and starts the job again after a
//! pause that doubles up to [`MAX_RESTART_DELAY`]. A job that returns has finished, which jobs
//! do only at shutdown. Aborting the supervisor task also aborts the job.
//!
//! Each job reports the start and end of every run through [`run_started`], [`run_finished`],
//! and [`run_failed`], and the time of its next run while it waits. Diagnostics read these
//! heartbeats from [`Jobs`] and mark a job stale when a run lasts longer than the job's limit
//! or the next run is overdue.

use std::{
    future::Future,
    panic::PanicHookInfo,
    sync::{Arc, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use sqlx::SqlitePool;
use tokio::{sync::watch, task::JoinHandle, time};

use crate::notifications::{Event, Notifier};

/// The pause before the first restart.
pub const FIRST_RESTART_DELAY: Duration = Duration::from_secs(1);
/// The longest pause between restarts.
pub const MAX_RESTART_DELAY: Duration = Duration::from_secs(300);
/// A job that ran this long before it failed restarts after the first delay again.
const STABLE_RUN: Duration = Duration::from_secs(600);
/// How long a waiting job may be past its next run before it counts as stale.
const STALE_GRACE: Duration = Duration::from_secs(120);

/// Where a supervisor reports restarts as `job_failed` notifications.
#[derive(Clone)]
pub struct JobReports {
    pool: SqlitePool,
    notifier: Notifier,
}

impl JobReports {
    pub fn new(pool: SqlitePool, notifier: Notifier) -> Self {
        Self { pool, notifier }
    }

    async fn job_failed(&self, job: &'static str) {
        let day = unix_now() / 86_400;
        let event = Event::JobFailed {
            job,
            day: i64::try_from(day).unwrap_or_default(),
        };
        if self.notifier.record(&self.pool, event).await.is_err() {
            tracing::warn!(job, "could not record the job failure notification");
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// What a job's last error was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobError {
    /// The job's task panicked and was restarted.
    Panicked,
    /// A run ended with an error; the job continues with its next run.
    Failed,
}

/// The state of a job in diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobState {
    /// A run is in progress.
    Running,
    /// Waiting for the next run, a settings change, or new work.
    Waiting,
    /// The job panicked and starts again after a pause.
    Restarting,
    /// A run takes longer than the job's limit, or the next run is overdue.
    Stale,
    /// The job ended, which happens only at shutdown.
    Stopped,
}

/// One job's heartbeat for diagnostics. Times are UTC Unix seconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct JobStatus {
    pub(crate) name: &'static str,
    pub(crate) state: JobState,
    pub(crate) last_started_at: Option<u64>,
    pub(crate) last_finished_at: Option<u64>,
    /// When the next run is due while the job waits, if it has a schedule.
    pub(crate) next_run_at: Option<u64>,
    pub(crate) last_error: Option<JobError>,
    pub(crate) last_error_at: Option<u64>,
    /// Restarts after a panic since the process started.
    pub(crate) restarts: u64,
}

struct Record {
    name: &'static str,
    /// The longest normal run; a longer one is stale.
    max_run: Duration,
    running_since: Option<Instant>,
    due: Option<Instant>,
    restarting: bool,
    stopped: bool,
    last_started_at: Option<u64>,
    last_finished_at: Option<u64>,
    next_run_at: Option<u64>,
    last_error: Option<JobError>,
    last_error_at: Option<u64>,
    restarts: u64,
}

impl Record {
    fn status(&self, now: Instant) -> JobStatus {
        let state = if self.stopped {
            JobState::Stopped
        } else if self.restarting {
            JobState::Restarting
        } else if let Some(since) = self.running_since {
            if now.saturating_duration_since(since) > self.max_run {
                JobState::Stale
            } else {
                JobState::Running
            }
        } else if self.due.is_some_and(|due| now > due + STALE_GRACE) {
            JobState::Stale
        } else {
            JobState::Waiting
        };
        JobStatus {
            name: self.name,
            state,
            last_started_at: self.last_started_at,
            last_finished_at: self.last_finished_at,
            next_run_at: self.next_run_at.filter(|_| self.running_since.is_none()),
            last_error: self.last_error,
            last_error_at: self.last_error_at,
            restarts: self.restarts,
        }
    }

    fn wait(&mut self, next: Option<Duration>) {
        self.running_since = None;
        self.due = next.map(|next| Instant::now() + next);
        self.next_run_at = next.map(|next| unix_now().saturating_add(next.as_secs()));
    }
}

/// The heartbeats of every supervised job, in the order the jobs started.
#[derive(Clone, Default)]
pub struct Jobs(Arc<std::sync::Mutex<Vec<Record>>>);

impl Jobs {
    fn register(&self, name: &'static str, max_run: Duration) -> usize {
        let mut records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        records.push(Record {
            name,
            max_run,
            running_since: None,
            due: None,
            restarting: false,
            stopped: false,
            last_started_at: None,
            last_finished_at: None,
            next_run_at: None,
            last_error: None,
            last_error_at: None,
            restarts: 0,
        });
        records.len() - 1
    }

    fn update(&self, index: usize, change: impl FnOnce(&mut Record)) {
        let mut records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(record) = records.get_mut(index) {
            change(record);
        }
    }

    /// The current status of every job.
    pub(crate) fn read(&self) -> Vec<JobStatus> {
        self.read_at(Instant::now())
    }

    fn read_at(&self, now: Instant) -> Vec<JobStatus> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|record| record.status(now))
            .collect()
    }
}

#[derive(Clone)]
struct Heartbeat {
    jobs: Jobs,
    index: usize,
}

tokio::task_local! {
    static HEARTBEAT: Heartbeat;
}

fn beat(change: impl FnOnce(&mut Record)) {
    let _ = HEARTBEAT.try_with(|heartbeat| heartbeat.jobs.update(heartbeat.index, change));
}

/// Marks the start of a run of the current job. Outside a supervised job it does nothing.
pub(crate) fn run_started() {
    beat(|record| {
        record.running_since = Some(Instant::now());
        record.last_started_at = Some(unix_now());
    });
}

/// Marks the end of a run, and when the next one is due if the job has a schedule.
pub(crate) fn run_finished(next: Option<Duration>) {
    beat(|record| {
        record.last_finished_at = Some(unix_now());
        record.wait(next);
    });
}

/// Marks the end of a run that failed. The job goes on with its next run.
pub(crate) fn run_failed(next: Option<Duration>) {
    beat(|record| {
        let now = unix_now();
        record.last_finished_at = Some(now);
        record.last_error = Some(JobError::Failed);
        record.last_error_at = Some(now);
        record.wait(next);
    });
}

/// Marks the current job as waiting outside a run, until `next` or, without it, for a settings
/// change or new work.
pub(crate) fn waiting(next: Option<Duration>) {
    beat(|record| record.wait(next));
}

/// Aborts the job when the supervisor is aborted or dropped.
struct Running(JoinHandle<()>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts background jobs that restart after a panic and report heartbeats to one [`Jobs`].
#[derive(Clone)]
pub struct Supervisor {
    stop: watch::Receiver<bool>,
    reports: Option<JobReports>,
    jobs: Jobs,
    first_delay: Duration,
}

impl Supervisor {
    /// Jobs end their restarts once `stop` is set and report restarts to `reports`.
    pub fn new(stop: watch::Receiver<bool>, reports: Option<JobReports>) -> Self {
        Self {
            stop,
            reports,
            jobs: Jobs::default(),
            first_delay: FIRST_RESTART_DELAY,
        }
    }

    /// The same supervisor and heartbeats with another stop signal, for a job that stops later
    /// than the others.
    pub fn with_stop(&self, stop: watch::Receiver<bool>) -> Self {
        Self {
            stop,
            ..self.clone()
        }
    }

    /// The heartbeats of the jobs this supervisor started.
    pub fn jobs(&self) -> Jobs {
        self.jobs.clone()
    }

    /// Runs `job` until it returns or `stop` is set, and restarts it after a panic. A run that
    /// lasts longer than `max_run` shows the job as stale.
    pub fn supervise<F, J>(
        &self,
        job: &'static str,
        max_run: Duration,
        mut start: F,
    ) -> JoinHandle<()>
    where
        F: FnMut() -> J + Send + 'static,
        J: Future<Output = ()> + Send + 'static,
    {
        let Self {
            mut stop,
            reports,
            jobs,
            first_delay,
        } = self.clone();
        let index = jobs.register(job, max_run);
        let heartbeat = Heartbeat {
            jobs: jobs.clone(),
            index,
        };
        tokio::spawn(async move {
            let mut delay = first_delay;
            loop {
                let started = Instant::now();
                jobs.update(index, |record| record.restarting = false);
                let mut running =
                    Running(tokio::spawn(HEARTBEAT.scope(heartbeat.clone(), start())));
                let result = (&mut running.0).await;
                let error = match result {
                    Err(error) if error.is_panic() => error,
                    _ => {
                        jobs.update(index, |record| {
                            record.stopped = true;
                            record.running_since = None;
                        });
                        return;
                    }
                };
                drop(error);
                jobs.update(index, |record| {
                    let now = unix_now();
                    record.running_since = None;
                    record.due = None;
                    record.next_run_at = None;
                    record.last_error = Some(JobError::Panicked);
                    record.last_error_at = Some(now);
                    record.restarts += 1;
                    record.restarting = true;
                });
                if *stop.borrow() {
                    jobs.update(index, |record| record.stopped = true);
                    return;
                }
                if started.elapsed() >= STABLE_RUN {
                    delay = first_delay;
                }
                tracing::error!(
                    job,
                    restart_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "background job stopped unexpectedly; restarting it"
                );
                if let Some(reports) = &reports {
                    reports.job_failed(job).await;
                }
                tokio::select! {
                    _ = stop.wait_for(|stopped| *stopped) => {
                        jobs.update(index, |record| record.stopped = true);
                        return;
                    }
                    () = time::sleep(delay) => {}
                }
                delay = (delay * 2).min(MAX_RESTART_DELAY);
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn with_first_delay(mut self, delay: Duration) -> Self {
        self.first_delay = delay;
        self
    }
}

/// Sends panics to the JSON log instead of plain text on standard error.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(log_panic));
}

fn log_panic(info: &PanicHookInfo<'_>) {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic without a message");
    let location = info
        .location()
        .map(|location| format!("{}:{}", location.file(), location.line()));
    let thread = std::thread::current();
    tracing::error!(
        panic = message,
        location = location.as_deref().unwrap_or("unknown"),
        thread = thread.name().unwrap_or("unnamed"),
        "a thread panicked"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::runtime_settings::RuntimeSettings;

    async fn reports(events: &'static str) -> (tempfile::TempDir, JobReports) {
        let directory = tempfile::tempdir().unwrap();
        let pool = crate::open_database(&directory.path().join("supervisor.db"))
            .await
            .unwrap();
        let settings = RuntimeSettings::detached(move |name| match name {
            "NOTIFICATION_WEBHOOK_URL" => Some("https://hooks.example.test/notify".to_owned()),
            "NOTIFICATION_EVENTS" => Some(events.to_owned()),
            _ => None,
        })
        .unwrap();
        let notifier = Notifier::new(&settings);
        (directory, JobReports::new(pool, notifier))
    }

    const LIMIT: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_job_whose_first_run_panics_is_restarted_and_reported() {
        let (_directory, reports) = reports("job_failed").await;
        let (stop, receiver) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let (done, mut finished) = watch::channel(false);
        let supervisor = Supervisor::new(receiver.clone(), Some(reports.clone()))
            .with_first_delay(Duration::from_millis(10));
        let jobs = supervisor.jobs();
        let task = supervisor.supervise("titles", LIMIT, {
            let runs = runs.clone();
            let receiver = receiver.clone();
            move || {
                let run = runs.fetch_add(1, Ordering::SeqCst);
                let mut receiver = receiver.clone();
                let done = done.clone();
                async move {
                    run_started();
                    assert!(run > 0, "synthetic failure in the first run");
                    run_finished(None);
                    done.send_replace(true);
                    let _ = receiver.wait_for(|stopped| *stopped).await;
                }
            }
        });
        time::timeout(Duration::from_secs(5), finished.wait_for(|done| *done))
            .await
            .expect("the job runs again")
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT event_key, event, payload FROM notification_outbox ORDER BY id")
                .fetch_all(&reports.pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].0.starts_with("job_failed:titles:"));
        assert_eq!(rows[0].1, "job_failed");
        assert_eq!(rows[0].2, r#"{"job":"titles"}"#);
        // The heartbeat shows the restart, the panic, and the finished second run.
        let [status] = jobs.read().try_into().unwrap();
        assert_eq!(status.name, "titles");
        assert_eq!(status.state, JobState::Waiting);
        assert_eq!(status.restarts, 1);
        assert_eq!(status.last_error, Some(JobError::Panicked));
        assert!(status.last_error_at.is_some());
        assert!(status.last_finished_at >= status.last_started_at);
        // Clean shutdown ends the job and the supervisor promptly.
        stop.send_replace(true);
        time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the supervisor stops")
            .unwrap();
        assert_eq!(jobs.read()[0].state, JobState::Stopped);
    }

    #[tokio::test]
    async fn restarts_back_off_and_stop_with_shutdown() {
        let (stop, receiver) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let supervisor =
            Supervisor::new(receiver, None).with_first_delay(Duration::from_millis(20));
        let jobs = supervisor.jobs();
        let task = supervisor.supervise("sampler", LIMIT, {
            let runs = runs.clone();
            move || {
                runs.fetch_add(1, Ordering::SeqCst);
                async { panic!("synthetic failure in every run") }
            }
        });
        time::sleep(Duration::from_millis(200)).await;
        // 20, 40, 80 ms pauses fit in 200 ms; the next one (160 ms) does not.
        let observed = runs.load(Ordering::SeqCst);
        assert!((3..=5).contains(&observed), "{observed} runs");
        let status = &jobs.read()[0];
        assert_eq!(status.state, JobState::Restarting);
        assert_eq!(status.restarts as usize, observed);
        stop.send_replace(true);
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("shutdown ends the pause")
            .unwrap();
    }

    #[tokio::test]
    async fn aborting_the_supervisor_aborts_the_job() {
        let (_stop, receiver) = watch::channel(false);
        let (alive, observed) = watch::channel(());
        let supervisor = Supervisor::new(receiver, None).supervise("monitor", LIMIT, move || {
            let observed = observed.clone();
            async move {
                let _observed = observed;
                std::future::pending::<()>().await;
            }
        });
        time::sleep(Duration::from_millis(50)).await;
        supervisor.abort();
        let _ = supervisor.await;
        // Every receiver is gone once the job's task was dropped.
        time::timeout(Duration::from_secs(1), alive.closed())
            .await
            .expect("the job ends with its supervisor");
    }

    #[tokio::test]
    async fn heartbeats_show_running_failed_and_stale_jobs() {
        let (_stop, receiver) = watch::channel(false);
        let supervisor = Supervisor::new(receiver, None);
        let jobs = supervisor.jobs();
        let (step, mut steps) = watch::channel(0);
        let (next, proceed) = watch::channel(0);
        let _task = supervisor.supervise("storage_check", Duration::from_millis(30), move || {
            let (step, mut proceed) = (step.clone(), proceed.clone());
            async move {
                run_started();
                step.send_replace(1);
                let _ = proceed.wait_for(|value| *value >= 1).await;
                run_failed(Some(Duration::from_secs(30)));
                step.send_replace(2);
                let _ = proceed.wait_for(|value| *value >= 2).await;
                waiting(None);
                step.send_replace(3);
                std::future::pending::<()>().await;
            }
        });
        let _ = steps.wait_for(|value| *value == 1).await;
        assert_eq!(jobs.read()[0].state, JobState::Running);
        // A run past the job's limit is stale.
        time::sleep(Duration::from_millis(60)).await;
        assert_eq!(jobs.read()[0].state, JobState::Stale);

        next.send_replace(1);
        let _ = steps.wait_for(|value| *value == 2).await;
        let status = jobs.read().remove(0);
        assert_eq!(status.state, JobState::Waiting);
        assert_eq!(status.last_error, Some(JobError::Failed));
        assert_eq!(status.restarts, 0);
        let next_run = status.next_run_at.unwrap();
        assert!((29..=31).contains(&(next_run - status.last_finished_at.unwrap())));
        // An overdue next run is stale once the grace has passed.
        let later = Instant::now() + Duration::from_secs(29) + STALE_GRACE;
        assert_eq!(jobs.read_at(later)[0].state, JobState::Waiting);
        let overdue = later + Duration::from_secs(3);
        assert_eq!(jobs.read_at(overdue)[0].state, JobState::Stale);

        // Without a schedule, a waiting job is never stale.
        next.send_replace(2);
        let _ = steps.wait_for(|value| *value == 3).await;
        let status = jobs
            .read_at(overdue + Duration::from_secs(86_400))
            .remove(0);
        assert_eq!(
            (status.state, status.next_run_at),
            (JobState::Waiting, None)
        );
        // Heartbeats outside a supervised job are ignored.
        run_started();
        run_finished(None);
        assert_eq!(jobs.read().len(), 1);
    }

    #[test]
    fn panics_are_logged_as_json_events() {
        #[derive(Clone, Default)]
        struct Buffer(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(log_panic));
        let result = tracing::subscriber::with_default(subscriber, || {
            std::panic::catch_unwind(|| panic!("synthetic panic for the log test"))
        });
        std::panic::set_hook(previous);
        assert!(result.is_err());
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let event: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(event["level"], "ERROR");
        assert_eq!(event["fields"]["message"], "a thread panicked");
        assert_eq!(event["fields"]["panic"], "synthetic panic for the log test");
        assert!(
            event["fields"]["location"]
                .as_str()
                .unwrap()
                .starts_with("src/supervisor.rs:")
        );
    }

    #[test]
    fn job_reports_are_cloneable_for_each_job() {
        fn clone<T: Clone>() {}
        clone::<JobReports>();
    }
}
