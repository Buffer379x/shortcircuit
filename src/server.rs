//! Serves one HTTP/1.1 listener with bounded connections.
//!
//! Each listener has its own connection budget, so a flood of connections on the public
//! listener cannot take the slots that the admin listener and its health check need. Every
//! connection must deliver a complete request head within the header timeout. The timer also
//! runs while a keep-alive connection waits for its next request, so idle connections are
//! closed after the same time. Request heads are limited to a bounded read buffer.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::pin,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request},
};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    time,
};
use tower_service::Service;

/// Time a client has to send a complete request head, and the longest a keep-alive
/// connection may wait for its next request.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest buffered request head. Larger heads receive `431`.
pub const MAX_REQUEST_HEAD_BYTES: usize = 64 * 1024;
/// Concurrent connections on the public listener.
pub const PUBLIC_MAX_CONNECTIONS: usize = 2_048;
/// Concurrent connections on the admin listener, separate from the public budget.
pub const ADMIN_MAX_CONNECTIONS: usize = 256;
/// The pause after an accept error other than a reset connection, such as a full descriptor
/// table, so the loop does not spin.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_secs(1);
/// At most one warning per listener in this interval while its connection budget is full.
const SATURATION_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Connection limits of one listener.
#[derive(Clone, Copy, Debug)]
pub struct ListenerLimits {
    name: &'static str,
    header_read_timeout: Duration,
    max_connections: usize,
}

impl ListenerLimits {
    pub const PUBLIC: Self = Self {
        name: "public",
        header_read_timeout: HEADER_READ_TIMEOUT,
        max_connections: PUBLIC_MAX_CONNECTIONS,
    };
    pub const ADMIN: Self = Self {
        name: "admin",
        header_read_timeout: HEADER_READ_TIMEOUT,
        max_connections: ADMIN_MAX_CONNECTIONS,
    };

    /// Custom limits, used by tests to keep timeouts and budgets small. Production uses
    /// [`Self::PUBLIC`] and [`Self::ADMIN`].
    pub fn new(
        name: &'static str,
        header_read_timeout: Duration,
        max_connections: usize,
    ) -> Result<Self, &'static str> {
        if header_read_timeout.is_zero() || max_connections == 0 {
            return Err("listener limits require a nonzero timeout and connection budget");
        }
        if u32::try_from(max_connections).is_err() {
            return Err("the connection budget is too large");
        }
        Ok(Self {
            name,
            header_read_timeout,
            max_connections,
        })
    }
}

/// Serves `router` on `listener` until `shutdown` completes, then stops accepting, asks open
/// connections to finish their current request, and returns once all of them closed.
/// Requests carry the TCP peer as `ConnectInfo<SocketAddr>`.
pub async fn serve_listener(
    listener: TcpListener,
    router: Router,
    limits: ListenerLimits,
    shutdown: impl Future<Output = ()> + Send,
) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let (close, closing) = watch::channel(false);
    let mut shutdown = pin!(shutdown);
    let mut reported: Option<Instant> = None;
    loop {
        let accepted = tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) if is_connection_error(&error) => continue,
            Err(error) => {
                tracing::error!(listener = limits.name, %error, "could not accept a connection");
                tokio::select! {
                    () = &mut shutdown => break,
                    () = time::sleep(ACCEPT_ERROR_PAUSE) => continue,
                }
            }
        };
        // Accept and close at once when the budget is full, so excess clients fail fast
        // instead of waiting in the kernel backlog.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            if reported.is_none_or(|at| at.elapsed() >= SATURATION_REPORT_INTERVAL) {
                reported = Some(Instant::now());
                tracing::warn!(
                    listener = limits.name,
                    limit = limits.max_connections,
                    "connection limit reached; refusing new connections"
                );
            }
            drop(stream);
            continue;
        };
        let router = router.clone();
        let closing = closing.clone();
        tokio::spawn(async move {
            connection(stream, peer, router, limits, closing).await;
            drop(slot);
        });
    }
    drop(listener);
    close.send_replace(true);
    // Every connection task holds one slot until it ends.
    let all = u32::try_from(limits.max_connections).unwrap_or(u32::MAX);
    let _ = slots.acquire_many(all).await;
    Ok(())
}

async fn connection(
    stream: TcpStream,
    peer: SocketAddr,
    router: Router,
    limits: ListenerLimits,
    mut closing: watch::Receiver<bool>,
) {
    let service = service_fn(move |request: hyper::Request<Incoming>| {
        let mut request: Request = request.map(Body::new);
        request.extensions_mut().insert(ConnectInfo(peer));
        let mut router = router.clone();
        async move { router.call(request).await }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout)
        .max_header_size(MAX_REQUEST_HEAD_BYTES)
        .max_buf_size(MAX_REQUEST_HEAD_BYTES);
    let mut connection = pin!(builder.serve_connection(TokioIo::new(stream), service));
    tokio::select! {
        result = connection.as_mut() => {
            if let Err(error) = result {
                tracing::debug!(listener = limits.name, %error, "connection ended with an error");
            }
            return;
        }
        _ = closing.wait_for(|closing| *closing) => {}
    }
    connection.as_mut().graceful_shutdown();
    if let Err(error) = connection.await {
        tracing::debug!(listener = limits.name, %error, "connection ended with an error");
    }
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// Raises the soft open-file limit to the hard limit, at most `MAX_OPEN_FILES`, so the
/// connection budgets, SQLite, and outgoing requests fit in the descriptor table.
#[cfg(unix)]
pub fn raise_open_file_limit() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    const MAX_OPEN_FILES: u64 = 65_536;
    let current = getrlimit(Resource::Nofile);
    let target = current
        .maximum
        .map_or(MAX_OPEN_FILES, |hard| hard.min(MAX_OPEN_FILES));
    if current.current.is_some_and(|soft| soft >= target) || current.current.is_none() {
        tracing::debug!(soft = ?current.current, hard = ?current.maximum, "open file limit kept");
        return;
    }
    match setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(target),
            maximum: current.maximum,
        },
    ) {
        Ok(()) => tracing::debug!(
            previous = ?current.current,
            soft = target,
            hard = ?current.maximum,
            "raised the open file limit"
        ),
        Err(error) => tracing::debug!(
            %error,
            soft = ?current.current,
            hard = ?current.maximum,
            "could not raise the open file limit"
        ),
    }
}

#[cfg(not(unix))]
pub fn raise_open_file_limit() {}
