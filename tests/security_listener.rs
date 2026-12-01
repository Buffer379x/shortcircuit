//! The real listener serve path on ephemeral ports: header and idle timeouts, request head
//! limits, separate connection budgets, the TCP peer, and graceful shutdown.

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use axum::{Router, extract::ConnectInfo, routing::get};
use shortcircuit::{
    AdminConfig, ListenerLimits, PublicHosts, TrustedProxies, admin_router, open_database,
    public_router, serve_listener,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::timeout,
};

const ORIGIN: &str = "https://admin.example";

struct Server {
    address: SocketAddr,
    stop: watch::Sender<bool>,
    task: JoinHandle<std::io::Result<()>>,
}

async fn start(router: Router, limits: ListenerLimits) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, mut stopped) = watch::channel(false);
    let task = tokio::spawn(serve_listener(listener, router, limits, async move {
        let _ = stopped.wait_for(|stopped| *stopped).await;
    }));
    Server {
        address,
        stop,
        task,
    }
}

fn limits(name: &'static str, header_timeout: Duration, connections: usize) -> ListenerLimits {
    ListenerLimits::new(name, header_timeout, connections).unwrap()
}

/// Reads until the server closes the connection or `wait` passes. Returns what was read and
/// whether the connection closed.
async fn read_until_closed(stream: &mut TcpStream, wait: Duration) -> (String, bool) {
    let mut received = Vec::new();
    let deadline = Instant::now() + wait;
    loop {
        let mut buffer = [0; 4096];
        let left = deadline.saturating_duration_since(Instant::now());
        match timeout(left, stream.read(&mut buffer)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return (String::from_utf8_lossy(&received).into(), true),
            Ok(Ok(read)) => received.extend_from_slice(&buffer[..read]),
            Err(_) => return (String::from_utf8_lossy(&received).into(), false),
        }
    }
}

/// Sends one request and returns the status code of the response.
async fn status(address: SocketAddr, head: &str) -> u16 {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    let (response, _) = read_until_closed(&mut stream, Duration::from_secs(5)).await;
    response
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no HTTP response: {response:?}"))
}

const LARGE_RESPONSE: usize = 32 * 1024 * 1024;

fn probe_router() -> Router {
    Router::new()
        .route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }),
        )
        .route("/large", get(|| async { vec![b'x'; LARGE_RESPONSE] }))
}

async fn database() -> (tempfile::TempDir, sqlx::SqlitePool) {
    let directory = tempfile::tempdir().unwrap();
    let pool = open_database(&directory.path().join("listener.db"))
        .await
        .unwrap();
    (directory, pool)
}

#[tokio::test]
async fn partial_and_empty_request_heads_are_closed_after_the_header_timeout() {
    let server = start(
        probe_router(),
        limits("test", Duration::from_millis(500), 16),
    )
    .await;
    let mut partial = TcpStream::connect(server.address).await.unwrap();
    partial
        .write_all(b"GET /peer HTTP/1.1\r\nHost: go.example\r\n")
        .await
        .unwrap();
    let mut empty = TcpStream::connect(server.address).await.unwrap();
    let started = Instant::now();
    let (response, closed) = read_until_closed(&mut partial, Duration::from_secs(3)).await;
    assert!(closed, "a partial head must not keep the connection open");
    assert!(
        response.is_empty() || response.starts_with("HTTP/1.1 408"),
        "{response:?}"
    );
    let (_, closed) = read_until_closed(&mut empty, Duration::from_secs(3)).await;
    assert!(closed, "a connection without a request must not stay open");
    assert!(started.elapsed() < Duration::from_millis(1_500 + 500));
}

#[tokio::test]
async fn keep_alive_connections_serve_requests_and_close_when_idle() {
    let server = start(
        probe_router(),
        limits("test", Duration::from_millis(500), 16),
    )
    .await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    for _ in 0..2 {
        stream
            .write_all(b"GET /peer HTTP/1.1\r\nHost: go.example\r\n\r\n")
            .await
            .unwrap();
        let mut buffer = [0; 1024];
        let read = timeout(Duration::from_secs(2), stream.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8_lossy(&buffer[..read]);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        // Handlers see the TCP peer.
        assert!(response.ends_with("127.0.0.1"), "{response}");
    }
    let (_, closed) = read_until_closed(&mut stream, Duration::from_secs(3)).await;
    assert!(closed, "an idle keep-alive connection must close");
}

#[tokio::test]
async fn request_head_limits_keep_their_responses() {
    let (_directory, pool) = database().await;
    let server = start(
        public_router(pool, PublicHosts::parse("go.example").unwrap()),
        limits("public", Duration::from_secs(5), 16),
    )
    .await;
    let long_path = format!("/{}", "a".repeat(9_000));
    assert_eq!(
        status(
            server.address,
            &format!("GET {long_path} HTTP/1.1\r\nHost: go.example\r\nConnection: close\r\n\r\n")
        )
        .await,
        414
    );
    let large_header = format!(
        "GET /x HTTP/1.1\r\nHost: go.example\r\nX-Padding: {}\r\nConnection: close\r\n\r\n",
        "a".repeat(70_000)
    );
    assert_eq!(status(server.address, &large_header).await, 431);
    // Hyper allows 100 header fields, including Host and Connection.
    let headers = |count: usize| {
        format!(
            "GET /x HTTP/1.1\r\nHost: go.example\r\n{}Connection: close\r\n\r\n",
            (0..count)
                .map(|index| format!("X-Header-{index}: 1\r\n"))
                .collect::<String>()
        )
    };
    assert_eq!(status(server.address, &headers(98)).await, 404);
    assert_eq!(status(server.address, &headers(99)).await, 431);
    // A head within the limits still reaches the router.
    let normal = format!(
        "GET /x HTTP/1.1\r\nHost: go.example\r\nX-Padding: {}\r\nConnection: close\r\n\r\n",
        "a".repeat(16_000)
    );
    assert_eq!(status(server.address, &normal).await, 404);
}

#[tokio::test]
async fn a_full_public_budget_leaves_the_admin_listener_ready() {
    let (_directory, pool) = database().await;
    let hosts = PublicHosts::parse("go.example").unwrap();
    let public = start(
        public_router(pool.clone(), hosts.clone()),
        limits("public", Duration::from_secs(30), 4),
    )
    .await;
    let admin = start(
        admin_router(pool, hosts, AdminConfig::new(ORIGIN, 8080).unwrap()),
        limits("admin", Duration::from_secs(30), 4),
    )
    .await;
    let readyz = "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let mut held = Vec::new();
    for _ in 0..4 {
        let mut stream = TcpStream::connect(public.address).await.unwrap();
        stream.write_all(b"GET /x HTTP/1.1\r\n").await.unwrap();
        held.push(stream);
    }
    // Give the accept loop time to hand out every slot.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut refused = TcpStream::connect(public.address).await.unwrap();
    let _ = refused
        .write_all(b"GET /x HTTP/1.1\r\nHost: go.example\r\n\r\n")
        .await;
    let (response, closed) = read_until_closed(&mut refused, Duration::from_secs(2)).await;
    assert!(closed && response.is_empty(), "{response:?}");
    assert_eq!(status(admin.address, readyz).await, 200);

    // Closing held connections frees their slots.
    drop(held);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        status(
            public.address,
            "GET /x HTTP/1.1\r\nHost: go.example\r\nConnection: close\r\n\r\n"
        )
        .await,
        404
    );
}

#[tokio::test]
async fn shutdown_finishes_after_open_connections_close() {
    let server = start(probe_router(), limits("test", Duration::from_secs(5), 4)).await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream
        .write_all(b"GET /peer HTTP/1.1\r\nHost: go.example\r\n\r\n")
        .await
        .unwrap();
    let mut buffer = [0; 1024];
    let read = stream.read(&mut buffer).await.unwrap();
    assert!(String::from_utf8_lossy(&buffer[..read]).starts_with("HTTP/1.1 200"));
    server.stop.send_replace(true);
    // The idle keep-alive connection is closed by the graceful shutdown.
    let (_, closed) = read_until_closed(&mut stream, Duration::from_secs(2)).await;
    assert!(closed);
    timeout(Duration::from_secs(2), server.task)
        .await
        .expect("serve returns after shutdown")
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect(server.address).await.is_err());
}

#[test]
fn listener_limits_reject_zero_values() {
    assert!(ListenerLimits::new("test", Duration::ZERO, 1).is_err());
    assert!(ListenerLimits::new("test", Duration::from_secs(1), 0).is_err());
}

#[tokio::test]
async fn one_peer_can_hold_only_its_share_of_the_connection_budget() {
    let limits = limits("public", Duration::from_secs(30), 16).with_max_connections_per_peer(2);
    let server = start(probe_router(), limits.clone()).await;
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        stream.write_all(b"GET /peer HTTP/1.1\r\n").await.unwrap();
        held.push(stream);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut refused = TcpStream::connect(server.address).await.unwrap();
    let _ = refused
        .write_all(b"GET /peer HTTP/1.1\r\nHost: go.example\r\n\r\n")
        .await;
    let (response, closed) = read_until_closed(&mut refused, Duration::from_secs(2)).await;
    assert!(closed && response.is_empty(), "{response:?}");
    drop(held.pop());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        status(
            server.address,
            "GET /peer HTTP/1.1\r\nHost: go.example\r\nConnection: close\r\n\r\n"
        )
        .await,
        200
    );

    // A trusted reverse proxy carries many clients and has no per-peer cap.
    let trusted = start(
        probe_router(),
        limits.with_trusted_peers(TrustedProxies::parse("127.0.0.1").unwrap()),
    )
    .await;
    let mut held = Vec::new();
    for _ in 0..4 {
        let mut stream = TcpStream::connect(trusted.address).await.unwrap();
        stream.write_all(b"GET /peer HTTP/1.1\r\n").await.unwrap();
        held.push(stream);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        status(
            trusted.address,
            "GET /peer HTTP/1.1\r\nHost: go.example\r\nConnection: close\r\n\r\n"
        )
        .await,
        200
    );
}

#[tokio::test]
async fn a_client_that_stops_reading_the_response_is_disconnected() {
    let limits =
        limits("test", Duration::from_secs(30), 4).with_write_timeout(Duration::from_millis(500));
    let server = start(probe_router(), limits).await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream
        .write_all(b"GET /large HTTP/1.1\r\nHost: go.example\r\n\r\n")
        .await
        .unwrap();
    // Read nothing while the server's writes stall, then drain what arrived.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut received = 0;
    let mut closed = false;
    let mut buffer = vec![0; 1 << 16];
    loop {
        match timeout(Duration::from_secs(3), stream.read(&mut buffer)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                closed = true;
                break;
            }
            Ok(Ok(read)) => received += read,
            Err(_) => break,
        }
    }
    assert!(closed, "the stalled connection stays open");
    assert!(received < LARGE_RESPONSE, "the whole response was sent");
}
