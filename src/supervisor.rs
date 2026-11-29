//! Keeps background jobs running.
//!
//! A job runs in its own task. If that task panics, the supervisor logs a JSON `error` event
//! that names the job, records a `job_failed` notification, and starts the job again after a
//! pause that doubles up to [`MAX_RESTART_DELAY`]. A job that returns has finished, which jobs
//! do only at shutdown. Aborting the supervisor task also aborts the job.

use std::{
    future::Future,
    panic::PanicHookInfo,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use sqlx::SqlitePool;
use tokio::{sync::watch, task::JoinHandle, time};

use crate::notifications::{Event, Notifier};

/// The pause before the first restart.
pub const FIRST_RESTART_DELAY: Duration = Duration::from_secs(1);
/// The longest pause between restarts.
pub const MAX_RESTART_DELAY: Duration = Duration::from_secs(300);
/// A job that ran this long before it failed restarts after the first delay again.
const STABLE_RUN: Duration = Duration::from_secs(600);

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
        let day = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() / 86_400);
        let event = Event::JobFailed {
            job,
            day: i64::try_from(day).unwrap_or_default(),
        };
        if self.notifier.record(&self.pool, event).await.is_err() {
            tracing::warn!(job, "could not record the job failure notification");
        }
    }
}

/// Aborts the job when the supervisor is aborted or dropped.
struct Running(JoinHandle<()>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs `job` until it returns or `stop` is set, and restarts it after a panic.
pub fn supervise<F, J>(
    job: &'static str,
    stop: watch::Receiver<bool>,
    reports: Option<JobReports>,
    start: F,
) -> JoinHandle<()>
where
    F: FnMut() -> J + Send + 'static,
    J: Future<Output = ()> + Send + 'static,
{
    supervise_with_delay(job, stop, reports, FIRST_RESTART_DELAY, start)
}

pub(crate) fn supervise_with_delay<F, J>(
    job: &'static str,
    mut stop: watch::Receiver<bool>,
    reports: Option<JobReports>,
    first_delay: Duration,
    mut start: F,
) -> JoinHandle<()>
where
    F: FnMut() -> J + Send + 'static,
    J: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut delay = first_delay;
        loop {
            let started = Instant::now();
            let mut running = Running(tokio::spawn(start()));
            let result = (&mut running.0).await;
            let error = match result {
                Ok(()) => return,
                Err(error) if error.is_panic() => error,
                Err(_) => return,
            };
            drop(error);
            if *stop.borrow() {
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
                _ = stop.wait_for(|stopped| *stopped) => return,
                () = time::sleep(delay) => {}
            }
            delay = (delay * 2).min(MAX_RESTART_DELAY);
        }
    })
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

    #[tokio::test]
    async fn a_job_whose_first_run_panics_is_restarted_and_reported() {
        let (_directory, reports) = reports("job_failed").await;
        let (stop, receiver) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let (done, mut finished) = watch::channel(false);
        let supervisor = supervise_with_delay(
            "titles",
            receiver.clone(),
            Some(reports.clone()),
            Duration::from_millis(10),
            {
                let runs = runs.clone();
                let receiver = receiver.clone();
                move || {
                    let run = runs.fetch_add(1, Ordering::SeqCst);
                    let mut receiver = receiver.clone();
                    let done = done.clone();
                    async move {
                        assert!(run > 0, "synthetic failure in the first run");
                        done.send_replace(true);
                        let _ = receiver.wait_for(|stopped| *stopped).await;
                    }
                }
            },
        );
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
        // Clean shutdown ends the job and the supervisor promptly.
        stop.send_replace(true);
        time::timeout(Duration::from_secs(2), supervisor)
            .await
            .expect("the supervisor stops")
            .unwrap();
    }

    #[tokio::test]
    async fn restarts_back_off_and_stop_with_shutdown() {
        let (stop, receiver) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let supervisor =
            supervise_with_delay("sampler", receiver, None, Duration::from_millis(20), {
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
        stop.send_replace(true);
        time::timeout(Duration::from_secs(1), supervisor)
            .await
            .expect("shutdown ends the pause")
            .unwrap();
    }

    #[tokio::test]
    async fn aborting_the_supervisor_aborts_the_job() {
        let (_stop, receiver) = watch::channel(false);
        let (alive, observed) = watch::channel(());
        let supervisor = supervise("monitor", receiver, None, move || {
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
