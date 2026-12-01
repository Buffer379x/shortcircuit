#![forbid(unsafe_code)]

use std::{
    env,
    error::Error,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    path::PathBuf,
    time::Duration,
};

use shortcircuit::{
    ADMIN_MAX_CONNECTIONS, AdminConfig, AdminServices, Analytics, Auth, BackupSchedule,
    BootstrapKind, Finished, JobReports, ListenerLimits, Monitor, Notifier, Operations,
    OperationsEnvironment, PUBLIC_MAX_CONNECTIONS, PublicControls, PublicHosts, RateLimit,
    RuntimeSettings, Supervisor, TitleLookup, TrustedProxies, admin_router_with,
    apply_pending_restore, connection_budgets, create_snapshot, data_lock, install_panic_hook,
    open_database_with_timeout, public_router_with_controls, raise_open_file_limit,
    restore_snapshot, serve_listener,
};
use tokio::{net::TcpListener, sync::watch, time};
use tracing_subscriber::EnvFilter;

type AppError = Box<dyn Error + Send + Sync>;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// How long the analytics writer may take to write the queue after HTTP shutdown.
const ANALYTICS_FLUSH: Duration = Duration::from_secs(5);
/// The unit of the run limits passed to `supervise`. A run longer than its job's limit shows the
/// job as stale in diagnostics.
const MINUTE: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

fn bind_address(variable: &str, default: &str) -> Result<SocketAddr, AppError> {
    let address = setting(variable, default)?;
    address
        .parse()
        .map_err(|_| io::Error::other(format!("invalid {variable}, expected IP:port")).into())
}

fn setting(variable: &str, default: &str) -> Result<String, AppError> {
    match env::var(variable) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error.into()),
    }
}

fn database_path() -> PathBuf {
    env::var_os("DATA_DIR")
        .map_or_else(|| PathBuf::from("data"), PathBuf::from)
        .join("shortcircuit.db")
}

fn busy_timeout() -> Result<Duration, AppError> {
    let ms = setting("SQLITE_BUSY_TIMEOUT_MS", "2000")?
        .parse::<u64>()
        .ok()
        .filter(|ms| (1..=10_000).contains(ms))
        .ok_or_else(|| io::Error::other("SQLITE_BUSY_TIMEOUT_MS must be 1 to 10000"))?;
    Ok(Duration::from_millis(ms))
}

async fn issue_bootstrap(kind: BootstrapKind) -> Result<(), AppError> {
    let database = database_path();
    let _lock = data_lock(&database, false)?;
    let pool = open_database_with_timeout(&database, busy_timeout()?).await?;
    let issued = Auth::new(pool.clone()).issue_bootstrap(kind).await;
    pool.close().await;
    let token = issued.map_err(|error| -> AppError {
        match (error, kind) {
            (shortcircuit::AuthError::Conflict, BootstrapKind::Setup) => io::Error::other(
                "an administrator already exists. Run `shortcircuit recovery-token` to reset the password",
            )
            .into(),
            (shortcircuit::AuthError::Conflict, BootstrapKind::Recovery) => io::Error::other(
                "no administrator exists yet. Run `shortcircuit setup-token` to create one",
            )
            .into(),
            (error, _) => error.into(),
        }
    })?;
    println!("{token}");
    eprintln!("The token is valid for 15 minutes and can be used once.");
    Ok(())
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

async fn wait_for_stop(mut receiver: watch::Receiver<bool>) {
    let _ = receiver.wait_for(|stopped| *stopped).await;
}

async fn signal_to_stop() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

fn rate_limit(variable: &str) -> Result<Option<RateLimit>, AppError> {
    let limit = setting(variable, "")?;
    if limit.is_empty() {
        return Ok(None);
    }
    let invalid = || {
        io::Error::other(format!(
            "invalid {variable}, expected per-peer,global per minute"
        ))
    };
    let (per_peer, global) = limit.split_once(',').ok_or_else(invalid)?;
    RateLimit::new(
        per_peer.parse().map_err(|_| invalid())?,
        global.parse().map_err(|_| invalid())?,
    )
    .map(Some)
    .map_err(|reason| io::Error::other(format!("invalid {variable}: {reason}")).into())
}

async fn serve() -> Result<(), AppError> {
    let open_files = raise_open_file_limit();
    let (public_budget, admin_budget) = connection_budgets(open_files);
    if (public_budget, admin_budget) != (PUBLIC_MAX_CONNECTIONS, ADMIN_MAX_CONNECTIONS) {
        tracing::warn!(
            open_files,
            public = public_budget,
            admin = admin_budget,
            "the open file limit is below the connection budgets; they were reduced to fit. Raise the hard limit, for example with --ulimit nofile=65536:65536"
        );
    }
    let database_busy_timeout = busy_timeout()?;
    // Container values for operational settings are start values. Settings > Operations can
    // override each one; they are validated here, before any migration runs.
    let operations_environment =
        OperationsEnvironment::from_env(|name| env::var(name).ok()).map_err(io::Error::other)?;
    let proxies =
        TrustedProxies::parse(&setting("TRUSTED_PROXIES", "")?).map_err(io::Error::other)?;
    let wide = proxies.wide_ranges();
    if !wide.is_empty() {
        tracing::warn!(
            ranges = %wide.join(","),
            "TRUSTED_PROXIES contains network ranges; every peer in them can set the client address, so enter only the proxy's exact address"
        );
    }
    let public_limits = ListenerLimits::PUBLIC
        .with_max_connections(public_budget)
        .with_trusted_peers(proxies.clone());
    let admin_limits = ListenerLimits::ADMIN
        .with_max_connections(admin_budget)
        .with_trusted_peers(proxies.clone());
    let public_controls = PublicControls {
        proxies: proxies.clone(),
        password: rate_limit("RATE_LIMIT_PUBLIC_PASSWORD")?.unwrap_or(RateLimit::PASSWORD_DEFAULT),
        password_link: rate_limit("RATE_LIMIT_PUBLIC_PASSWORD_LINK")?
            .unwrap_or(RateLimit::PASSWORD_LINK_DEFAULT),
        public: rate_limit("RATE_LIMIT_PUBLIC")?,
    };
    let public_addr = bind_address("PUBLIC_BIND", "127.0.0.1:8080")?;
    let admin_addr = bind_address("ADMIN_BIND", "127.0.0.1:8081")?;
    let hosts = PublicHosts::parse(&setting("PUBLIC_HOSTS", "localhost,127.0.0.1,[::1]")?)
        .map_err(io::Error::other)?;
    let admin_origin = setting("ADMIN_ORIGIN", "http://localhost:8081")?;
    // Validate the origin before any migration runs.
    AdminConfig::new(&admin_origin, 0).map_err(io::Error::other)?;
    if env::var_os("ADMIN_TOKEN_FILE").is_some() {
        return Err(io::Error::other(
            "Remove ADMIN_TOKEN_FILE. Use setup-token and create scoped API keys.",
        )
        .into());
    }
    let database = database_path();
    let (_lock, restore_applied) = apply_pending_restore(&database).await?;
    let pool = open_database_with_timeout(&database, database_busy_timeout).await?;
    // Load the settings first: they decide whether the restore entry queues a notification.
    let settings = RuntimeSettings::load(&pool, operations_environment).await?;
    if let Some(applied) = restore_applied {
        Operations::record_startup_restore(&pool, applied).await;
    }
    // Keys bound to a host that is not configured are refused; a host missing from
    // PUBLIC_HOSTS may be a configuration mistake, so this only warns and stores nothing.
    match Auth::new(pool.clone())
        .keys_with_unavailable_host(&hosts)
        .await
    {
        Ok(keys) if keys.is_empty() => {}
        Ok(keys) => tracing::warn!(
            count = keys.len(),
            "API keys are bound to domains that are not configured or were deleted; they are refused"
        ),
        Err(_) => tracing::warn!("could not check the domains of API keys"),
    }
    // Each job reads the effective settings and idles while its feature is off.
    let notifier = Notifier::new(&settings);
    let titles = TitleLookup::new(&settings);
    let monitor = Monitor::new(&settings, notifier.clone());
    let backup_schedule = BackupSchedule::new(&settings, notifier.clone());
    let (stop, receiver) = watch::channel(false);
    // Each job restarts after a panic and reports its heartbeat to diagnostics; aborting its
    // supervisor also stops the job.
    let supervisor = Supervisor::new(
        receiver.clone(),
        Some(JobReports::new(pool.clone(), notifier.clone())),
    );
    let operations = Operations::new(database.clone())
        .with_settings(settings.clone())
        .with_jobs(supervisor.jobs());
    // Listen only after restores and migrations, so early requests are refused, not stalled.
    let public_socket = TcpListener::bind(public_addr).await?;
    let public_port = public_socket.local_addr()?.port();
    let config = AdminConfig::new(&admin_origin, public_port)
        .map_err(io::Error::other)?
        .with_access_controls(
            proxies,
            rate_limit("RATE_LIMIT_LOGIN")?.unwrap_or(RateLimit::PASSWORD_DEFAULT),
            rate_limit("RATE_LIMIT_SENSITIVE")?.unwrap_or(RateLimit::SENSITIVE_DEFAULT),
            rate_limit("RATE_LIMIT_API")?.unwrap_or(RateLimit::ADMIN_DEFAULT),
        );
    let config = match env::var("SHORTCODE_LENGTH") {
        Ok(value) => {
            let length = value.parse().map_err(|_| {
                io::Error::other("SHORTCODE_LENGTH must be an integer from 8 to 32")
            })?;
            config
                .with_shortcode_length(length)
                .map_err(io::Error::other)?
        }
        Err(env::VarError::NotPresent) => config,
        Err(error) => return Err(error.into()),
    };
    // Request heads the HTTP parser refuses count toward the unauthenticated admin budget.
    let admin_limits = admin_limits.with_malformed_requests(config.malformed_requests());

    let admin_socket = TcpListener::bind(admin_addr).await?;
    tracing::info!(
        public = %public_socket.local_addr()?,
        admin = %admin_socket.local_addr()?,
        version = env!("CARGO_PKG_VERSION"),
        "ShortCircuit ready"
    );

    let (analytics, analytics_jobs) = Analytics::prepare(pool.clone()).await?;
    // The writer has its own stop signal, so it writes the queue after HTTP shutdown even while
    // lingering connections still hold analytics handles.
    let (writer_stop, writer_stopped) = watch::channel(false);
    let mut writer = {
        let jobs = analytics_jobs.clone();
        let stopped = writer_stopped.clone();
        supervisor
            .with_stop(writer_stopped)
            .supervise("analytics_writer", MINUTE * 2, move || {
                jobs.writer(stopped.clone())
            })
    };
    let mut retention = {
        let jobs = analytics_jobs.clone();
        let receiver = receiver.clone();
        supervisor.supervise("retention", MINUTE * 5, move || {
            jobs.retention(receiver.clone())
        })
    };
    let mut storage_check = {
        let jobs = analytics_jobs.clone();
        let receiver = receiver.clone();
        supervisor.supervise("storage_check", MINUTE * 2, move || {
            jobs.storage_check(receiver.clone())
        })
    };
    let sampler = {
        let operations = operations.clone();
        let receiver = receiver.clone();
        supervisor.supervise("sampler", MINUTE, move || {
            operations.sample_resources(receiver.clone())
        })
    };
    let monitoring = {
        let monitor = monitor.clone();
        let pool = pool.clone();
        let receiver = receiver.clone();
        supervisor.supervise("monitor", MINUTE * 15, move || {
            let (monitor, pool, receiver) = (monitor.clone(), pool.clone(), receiver.clone());
            async move { monitor.run(pool, receiver).await }
        })
    };
    let notification_job = {
        let notifier = notifier.clone();
        let pool = pool.clone();
        let receiver = receiver.clone();
        let directory = database
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        // Only the counter, so the notifier never keeps the analytics writer alive.
        let dropped = analytics.dropped_counter();
        supervisor.supervise("notifications", MINUTE * 15, move || {
            let (notifier, pool, receiver) = (notifier.clone(), pool.clone(), receiver.clone());
            let (directory, dropped) = (directory.clone(), dropped.clone());
            async move { notifier.run(pool, directory, Some(dropped), receiver).await }
        })
    };
    let title_job = {
        let titles = titles.clone();
        let pool = pool.clone();
        let receiver = receiver.clone();
        supervisor.supervise("titles", MINUTE * 15, move || {
            let (titles, pool, receiver) = (titles.clone(), pool.clone(), receiver.clone());
            async move { titles.run(pool, receiver).await }
        })
    };
    let mut scheduled = {
        let pool = pool.clone();
        let directory = database.with_file_name("backups");
        let receiver = receiver.clone();
        supervisor.supervise("backups", MINUTE * 120, move || {
            backup_schedule
                .clone()
                .run(pool.clone(), directory.clone(), receiver.clone())
        })
    };
    let public = serve_listener(
        public_socket,
        public_router_with_controls(
            pool.clone(),
            hosts.clone(),
            public_port,
            Some(analytics.clone()),
            public_controls,
        ),
        public_limits,
        wait_for_stop(receiver.clone()),
    );
    let admin = serve_listener(
        admin_socket,
        admin_router_with(
            pool.clone(),
            hosts,
            config,
            AdminServices {
                analytics: Some(analytics),
                operations: Some(operations),
                monitor: Some(monitor),
                titles: Some(titles),
                notifications: Some(notifier),
                runtime_settings: Some(settings),
            },
        ),
        admin_limits,
        wait_for_stop(receiver),
    );
    let stop_deadline = async move {
        if signal_to_stop().await.is_err() {
            tracing::warn!("could not listen for shutdown signals");
        }
        stop.send_replace(true);
        time::sleep(SHUTDOWN_GRACE).await;
    };
    let result = tokio::select! {
        result = async { tokio::try_join!(public, admin) } => result.map(|_| ()),
        () = stop_deadline => {
            tracing::warn!("HTTP shutdown deadline reached; closing the remaining connections");
            Ok(())
        }
    };
    // Events from connections that are still open after this count as dropped.
    let failures = analytics_jobs.write_failures();
    writer_stop.send_replace(true);
    // The supervised writer drains the queue on its signal. One stopped while it waited to
    // restart after a panic did not, so a last pass writes what it left, and the log says so.
    let flushed = async {
        if (&mut writer).await.is_err() {
            tracing::warn!("analytics writer stopped unexpectedly");
        }
        analytics_jobs.finish(failures).await
    };
    match time::timeout(ANALYTICS_FLUSH, flushed).await {
        Ok(Finished {
            lost: 0,
            restarting,
        }) => {
            tracing::info!(restarting, "analytics queue written");
        }
        Ok(Finished { lost, restarting }) => tracing::warn!(
            lost,
            restarting,
            "analytics events could not be written at shutdown; they count as dropped"
        ),
        Err(_) => {
            writer.abort();
            tracing::warn!(
                "analytics flush deadline reached; queued analytics events were not written"
            );
        }
    }
    // Retention and the storage check stop between chunks once `stop` is set.
    let analytics_background = async {
        let _ = (&mut retention).await;
        let _ = (&mut storage_check).await;
    };
    if time::timeout(Duration::from_secs(2), analytics_background)
        .await
        .is_err()
    {
        retention.abort();
        storage_check.abort();
        tracing::warn!("analytics retention shutdown deadline reached");
    }
    for task in [monitoring, title_job, notification_job, sampler] {
        task.abort();
        let _ = task.await;
    }
    match time::timeout(Duration::from_secs(5), &mut scheduled).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!("scheduled backup job stopped unexpectedly"),
        Err(_) => {
            scheduled.abort();
            tracing::warn!("scheduled backup shutdown deadline reached");
        }
    }
    if time::timeout(Duration::from_secs(2), pool.close())
        .await
        .is_err()
    {
        tracing::warn!("database pool shutdown deadline reached");
    }
    result?;
    Ok(())
}

async fn backup() -> Result<(), AppError> {
    let database = database_path();
    let _lock = data_lock(&database, false)?;
    if !database.is_file() {
        return Err(io::Error::other("no ShortCircuit database exists").into());
    }
    let pool = open_database_with_timeout(&database, busy_timeout()?).await?;
    let result = create_snapshot(&pool, &database.with_file_name("backups")).await;
    Operations::record_backup_result(&database, result.is_ok()).await;
    pool.close().await;
    println!("{}", result?.display());
    Ok(())
}

async fn restore(source: PathBuf) -> Result<(), AppError> {
    if let Err(error) = std::fs::File::open(&source) {
        return Err(io::Error::new(
            error.kind(),
            format!(
                "cannot read {}: {error}. The file must be readable by the user that runs \
                 ShortCircuit (UID 10001 in the container image), for example after chmod 644",
                source.display()
            ),
        )
        .into());
    }
    let result = restore_snapshot(&database_path(), &source).await?;
    println!(
        "Restored database schema {} from snapshot created at UTC Unix timestamp {}",
        result.schema_version, result.created_at
    );
    if let Some(current) = result.upgraded_to {
        println!(
            "Upgraded the restored database from schema {} to schema {current}",
            result.schema_version
        );
    }
    if let Some(path) = result.rollback {
        if result.rollback_is_snapshot {
            println!("Rollback snapshot: {}", path.display());
        } else {
            println!("Saved previous database file: {}", path.display());
        }
    }
    Ok(())
}

fn healthcheck() -> Result<(), AppError> {
    let mut address = bind_address("ADMIN_BIND", "127.0.0.1:8081")?;
    if address.ip().is_unspecified() {
        let new_address = if address.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        };
        address.set_ip(new_address);
    }
    let mut stream = TcpStream::connect_timeout(&address, PROBE_TIMEOUT)?;
    stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    stream.write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = [0; 13];
    stream.read_exact(&mut status)?;
    if &status != b"HTTP/1.1 200 " {
        return Err(io::Error::other("admin listener is not ready").into());
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    // Print errors with their message rather than a debug representation.
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), AppError> {
    let mut arguments = env::args_os().skip(1);
    let command = arguments.next();
    let target = arguments.next();
    let confirmation = arguments.next();
    let extra = arguments.next();
    match (command, target, confirmation, extra) {
        (Some(command), None, None, None) if command == "healthcheck" => healthcheck(),
        (Some(command), None, None, None) if command == "setup-token" => {
            runtime()?.block_on(issue_bootstrap(BootstrapKind::Setup))
        }
        (Some(command), None, None, None) if command == "recovery-token" => {
            runtime()?.block_on(issue_bootstrap(BootstrapKind::Recovery))
        }
        (Some(command), None, None, None) if command == "--version" => {
            match shortcircuit::build_revision() {
                Some(revision) => println!("shortcircuit {} ({revision})", env!("CARGO_PKG_VERSION")),
                None => println!("shortcircuit {}", env!("CARGO_PKG_VERSION")),
            }
            Ok(())
        }
        (Some(command), None, None, None) if command == "backup" => {
            runtime()?.block_on(backup())
        }
        (Some(command), Some(source), Some(confirm), None)
            if command == "restore" && confirm == "--confirm" =>
        {
            runtime()?.block_on(restore(PathBuf::from(source)))
        }
        (None, None, None, None) => {
            let level = setting("LOG_LEVEL", "info")?;
            let filter =
                EnvFilter::try_new(level).map_err(|_| io::Error::other("invalid LOG_LEVEL"))?;
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .json()
                .init();
            install_panic_hook();
            runtime()?.block_on(serve())
        }
        _ => Err(io::Error::other(
            "usage: shortcircuit [healthcheck|setup-token|recovery-token|backup|restore FILE --confirm|--version]",
        )
        .into()),
    }
}
