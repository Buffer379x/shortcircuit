//! Serves one HTTP/1.1 listener with bounded connections.
//!
//! Each listener has its own connection budget, so a flood of connections on the public
//! listener cannot take the slots that the admin listener and its health check need. Every
//! connection must deliver a complete request head within the header timeout. The timer also
//! runs while a keep-alive connection waits for its next request, so idle connections are
//! closed after the same time. Request heads are limited to a bounded read buffer. One
//! untrusted peer may hold only a part of a listener's budget, and a connection whose
//! response writes make no progress for the write timeout is closed.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::{Pin, pin},
    sync::{Arc, Mutex},
    task::{Context, Poll},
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
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    time::{self, Sleep},
};
use tower_service::Service;

use crate::rate_limit::{MalformedRequests, TrustedProxies, budget_key};

/// Time a client has to send a complete request head, and the longest a keep-alive
/// connection may wait for its next request.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest buffered request head. Larger heads receive `431`.
pub const MAX_REQUEST_HEAD_BYTES: usize = 64 * 1024;
/// Concurrent connections on the public listener, if the open-file limit allows them.
pub const PUBLIC_MAX_CONNECTIONS: usize = 2_048;
/// Concurrent connections on the admin listener, separate from the public budget.
pub const ADMIN_MAX_CONNECTIONS: usize = 256;
/// Concurrent public connections of one untrusted peer (an IPv4 address or IPv6 /64).
pub const PUBLIC_MAX_CONNECTIONS_PER_PEER: usize = 64;
/// Concurrent admin connections of one untrusted peer.
pub const ADMIN_MAX_CONNECTIONS_PER_PEER: usize = 32;
/// The longest a response write may make no progress, for example because the client stopped
/// reading, before the connection is closed.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// File descriptors kept free for SQLite, outgoing requests, files, and logs.
const RESERVED_DESCRIPTORS: usize = 128;
/// The smallest connection budget per listener.
const MIN_CONNECTIONS: usize = 16;
/// The pause after an accept error other than a reset connection, such as a full descriptor
/// table, so the loop does not spin.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_secs(1);
/// At most one warning per listener and kind in this interval while a budget is full.
const SATURATION_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Connection limits of one listener.
#[derive(Clone, Debug)]
pub struct ListenerLimits {
    name: &'static str,
    header_read_timeout: Duration,
    write_timeout: Duration,
    max_connections: usize,
    max_connections_per_peer: usize,
    /// Peers without a per-peer cap: the reverse proxies all clients come through.
    trusted: TrustedProxies,
    /// Where requests that the HTTP parser refuses are charged, if anywhere.
    malformed: Option<MalformedRequests>,
}

impl ListenerLimits {
    pub const PUBLIC: Self = Self {
        name: "public",
        header_read_timeout: HEADER_READ_TIMEOUT,
        write_timeout: WRITE_TIMEOUT,
        max_connections: PUBLIC_MAX_CONNECTIONS,
        max_connections_per_peer: PUBLIC_MAX_CONNECTIONS_PER_PEER,
        trusted: TrustedProxies::NONE,
        malformed: None,
    };
    pub const ADMIN: Self = Self {
        name: "admin",
        header_read_timeout: HEADER_READ_TIMEOUT,
        write_timeout: WRITE_TIMEOUT,
        max_connections: ADMIN_MAX_CONNECTIONS,
        max_connections_per_peer: ADMIN_MAX_CONNECTIONS_PER_PEER,
        trusted: TrustedProxies::NONE,
        malformed: None,
    };

    /// Custom limits, used by tests to keep timeouts and budgets small. Production uses
    /// [`Self::PUBLIC`] and [`Self::ADMIN`]. The per-peer cap is the whole budget, and writes
    /// use [`WRITE_TIMEOUT`], unless changed.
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
            write_timeout: WRITE_TIMEOUT,
            max_connections,
            max_connections_per_peer: max_connections,
            trusted: TrustedProxies::NONE,
            malformed: None,
        })
    }

    /// Replaces the connection budget, for example to fit the open-file limit. A smaller budget
    /// also lowers the per-peer cap to at most a quarter of it, so one client can never hold the
    /// whole listener.
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.clamp(1, u32::MAX as usize);
        self.max_connections_per_peer = self
            .max_connections_per_peer
            .min((self.max_connections / 4).max(1));
        self
    }

    pub fn with_max_connections_per_peer(mut self, max_connections_per_peer: usize) -> Self {
        self.max_connections_per_peer = max_connections_per_peer.max(1);
        self
    }

    pub fn with_write_timeout(mut self, write_timeout: Duration) -> Self {
        if !write_timeout.is_zero() {
            self.write_timeout = write_timeout;
        }
        self
    }

    /// Charges each request head that the HTTP parser refuses, such as a header value with a
    /// control byte, which never reaches the router.
    pub fn with_malformed_requests(mut self, charge: MalformedRequests) -> Self {
        self.malformed = Some(charge);
        self
    }

    /// Exempts trusted reverse proxies from the per-peer cap.
    pub fn with_trusted_peers(mut self, trusted: TrustedProxies) -> Self {
        self.trusted = trusted;
        self
    }
}

/// The public and admin connection budgets that fit in `open_files` descriptors, keeping
/// a reserve for SQLite, outgoing requests, and files. `None` means no limit is known.
pub fn connection_budgets(open_files: Option<u64>) -> (usize, usize) {
    let Some(open_files) = open_files else {
        return (PUBLIC_MAX_CONNECTIONS, ADMIN_MAX_CONNECTIONS);
    };
    let available = usize::try_from(open_files)
        .unwrap_or(usize::MAX)
        .saturating_sub(RESERVED_DESCRIPTORS);
    let admin = ADMIN_MAX_CONNECTIONS
        .min(available / 4)
        .max(MIN_CONNECTIONS);
    let public = PUBLIC_MAX_CONNECTIONS
        .min(available.saturating_sub(admin))
        .max(MIN_CONNECTIONS);
    (public, admin)
}

/// Open connections per untrusted peer. Entries exist only for open connections.
#[derive(Clone, Default)]
struct Peers(Arc<Mutex<HashMap<IpAddr, usize>>>);

struct PeerSlot {
    peers: Peers,
    key: IpAddr,
}

impl Peers {
    fn acquire(&self, key: IpAddr, limit: usize) -> Option<PeerSlot> {
        let mut peers = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = peers.entry(key).or_default();
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(PeerSlot {
            peers: self.clone(),
            key,
        })
    }
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut peers = self
            .peers
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = peers.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                peers.remove(&self.key);
            }
        }
    }
}

/// Logs one warning per interval.
struct Report(Option<Instant>);

impl Report {
    fn due(&mut self) -> bool {
        let due = self
            .0
            .is_none_or(|at| at.elapsed() >= SATURATION_REPORT_INTERVAL);
        if due {
            self.0 = Some(Instant::now());
        }
        due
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
    let peers = Peers::default();
    let (close, closing) = watch::channel(false);
    let mut shutdown = pin!(shutdown);
    let mut full = Report(None);
    let mut peer_full = Report(None);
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
        // Accept and close at once when a budget is full, so excess clients fail fast
        // instead of waiting in the kernel backlog.
        let address = peer.ip().to_canonical();
        let peer_slot = if limits.trusted.contains(address) {
            None
        } else {
            let Some(slot) = peers.acquire(budget_key(address), limits.max_connections_per_peer)
            else {
                if peer_full.due() {
                    tracing::warn!(
                        listener = limits.name,
                        limit = limits.max_connections_per_peer,
                        "connection limit per client reached; refusing its new connections"
                    );
                }
                drop(stream);
                continue;
            };
            Some(slot)
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            if full.due() {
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
        let limits = limits.clone();
        tokio::spawn(async move {
            connection(stream, peer, router, &limits, closing).await;
            drop(slot);
            drop(peer_slot);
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
    limits: &ListenerLimits,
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
    let io = TokioIo::new(WriteDeadline::new(stream, limits.write_timeout));
    let mut connection = pin!(builder.serve_connection(io, service));
    tokio::select! {
        result = connection.as_mut() => {
            if let Err(error) = result {
                connection_error(limits, peer, &error);
            }
            return;
        }
        _ = closing.wait_for(|closing| *closing) => {}
    }
    connection.as_mut().graceful_shutdown();
    if let Err(error) = connection.await {
        connection_error(limits, peer, &error);
    }
}

fn connection_error(limits: &ListenerLimits, peer: SocketAddr, error: &hyper::Error) {
    if error.is_parse()
        && let Some(charge) = &limits.malformed
    {
        charge.charge(peer.ip());
    }
    tracing::debug!(listener = limits.name, %error, "connection ended with an error");
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// Closes a connection whose writes make no progress for `timeout`. Reads are unchanged:
/// the header timeout and the body deadlines bound them.
struct WriteDeadline {
    inner: TcpStream,
    timeout: Duration,
    stalled: Option<Pin<Box<Sleep>>>,
}

impl WriteDeadline {
    fn new(inner: TcpStream, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            stalled: None,
        }
    }

    /// Tracks a pending write; the error closes the connection once the timeout passed.
    fn track<T>(
        &mut self,
        result: Poll<io::Result<T>>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<T>> {
        if result.is_ready() {
            self.stalled = None;
            return result;
        }
        let timeout = self.timeout;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(time::sleep(timeout)));
        match stalled.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client stopped reading the response",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for WriteDeadline {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for WriteDeadline {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.track(result, cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.track(result, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_flush(cx);
        this.track(result, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.track(result, cx)
    }
}

/// Raises the soft open-file limit to the hard limit, at most `MAX_OPEN_FILES`, so the
/// connection budgets, SQLite, and outgoing requests fit in the descriptor table. Returns the
/// effective soft limit, or `None` if it is unlimited or unknown.
#[cfg(unix)]
pub fn raise_open_file_limit() -> Option<u64> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    const MAX_OPEN_FILES: u64 = 65_536;
    let current = getrlimit(Resource::Nofile);
    let soft = current.current?;
    let target = current
        .maximum
        .map_or(MAX_OPEN_FILES, |hard| hard.min(MAX_OPEN_FILES));
    if soft >= target {
        tracing::debug!(soft, hard = ?current.maximum, "open file limit kept");
        return Some(soft);
    }
    match setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(target),
            maximum: current.maximum,
        },
    ) {
        Ok(()) => {
            tracing::debug!(
                previous = soft,
                soft = target,
                hard = ?current.maximum,
                "raised the open file limit"
            );
            Some(target)
        }
        Err(error) => {
            tracing::warn!(
                %error,
                soft,
                hard = ?current.maximum,
                "could not raise the open file limit"
            );
            Some(soft)
        }
    }
}

#[cfg(not(unix))]
pub fn raise_open_file_limit() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_smaller_budget_lowers_the_per_peer_cap() {
        let defaults = ListenerLimits::ADMIN.with_max_connections(ADMIN_MAX_CONNECTIONS);
        assert_eq!(
            defaults.max_connections_per_peer,
            ADMIN_MAX_CONNECTIONS_PER_PEER
        );
        let small = ListenerLimits::ADMIN.with_max_connections(32);
        assert_eq!(small.max_connections_per_peer, 8);
        let tiny = ListenerLimits::PUBLIC.with_max_connections(2);
        assert_eq!(tiny.max_connections_per_peer, 1);
    }

    #[test]
    fn budgets_fit_the_open_file_limit() {
        assert_eq!(connection_budgets(None), (2_048, 256));
        assert_eq!(connection_budgets(Some(65_536)), (2_048, 256));
        assert_eq!(connection_budgets(Some(1_024)), (672, 224));
        assert_eq!(connection_budgets(Some(256)), (96, 32));
        assert_eq!(connection_budgets(Some(64)), (16, 16));
    }
}
