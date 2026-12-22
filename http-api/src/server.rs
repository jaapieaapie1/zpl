//! The accept loop: HTTP/1.1 over TCP with keep-alive, like `axum::serve`, plus what it
//! lacks:
//! - A header read timeout ([`ServeConfig::header_read_timeout`]): a client that opens a
//!   connection and sends a request head slowly or partly (slowloris), or leaves a
//!   keep-alive connection idle, is disconnected after it. Without one such connections
//!   stayed open until shutdown.
//! - A connection cap ([`ServeConfig::max_connections`]): at the cap, new connections
//!   wait in the listen backlog instead of failing `accept` for lack of file descriptors.
//! - Graceful shutdown bounded by a drain timeout: on the signal, stop accepting, let
//!   open requests finish and close idle connections, but give up after the timeout.
//!
//! Each request carries the peer address as `ConnectInfo<SocketAddr>`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower_service::Service as _;

/// Default for [`ServeConfig::header_read_timeout`]. Longer than the idle keep-alive
/// timeout of the usual proxies in front (nginx and AWS load balancers: 60 s): idle
/// keep-alive connections are closed after it too, and closing them before the proxy
/// does risks a request racing the close (a 502 at the proxy).
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(65);
/// File descriptors kept free for everything but connections (files, the console and
/// RabbitMQ clients, telemetry).
const SPARE_FDS: usize = 256;
/// Most connections when the open-files limit is unknown or unlimited.
const MAX_CONNECTIONS_CEILING: usize = 65_536;

#[derive(Clone, Copy, Debug)]
pub struct ServeConfig {
    /// How long a connection may take to send a request head, counted from when the
    /// connection is ready for one (accepted, or done with the previous request).
    pub header_read_timeout: Duration,
    /// Most connections open at once.
    pub max_connections: usize,
    /// How long open requests may take to finish after the shutdown signal.
    pub drain_timeout: Duration,
}

impl ServeConfig {
    /// The defaults, with a connection cap below `open_files_limit` (the process's soft
    /// limit, when known); `ZPL_HEADER_READ_TIMEOUT_SECS` and `ZPL_MAX_CONNECTIONS`
    /// override them.
    pub fn from_env(open_files_limit: Option<u64>, drain_timeout: Duration) -> Result<ServeConfig, String> {
        let parse = |name: &str| match std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(v) => match v.parse::<u64>() {
                Ok(n) if n > 0 => Ok(Some(n)),
                _ => Err(format!("{name}: expected a positive whole number, got {v:?}")),
            },
        };
        let header_read_timeout =
            parse("ZPL_HEADER_READ_TIMEOUT_SECS")?.map_or(DEFAULT_HEADER_READ_TIMEOUT, Duration::from_secs);
        let max_connections = match parse("ZPL_MAX_CONNECTIONS")? {
            Some(n) => n as usize,
            None => default_max_connections(open_files_limit),
        };
        Ok(ServeConfig { header_read_timeout, max_connections, drain_timeout })
    }
}

fn default_max_connections(open_files_limit: Option<u64>) -> usize {
    match open_files_limit {
        Some(limit) => usize::try_from(limit)
            .unwrap_or(usize::MAX)
            .saturating_sub(SPARE_FDS)
            .clamp(64, MAX_CONNECTIONS_CEILING),
        None => MAX_CONNECTIONS_CEILING,
    }
}

/// Serves `router` on `listener` until `shutdown` resolves, then drains for at most
/// `config.drain_timeout`. Returns whether every connection closed within it.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    config: ServeConfig,
    shutdown: impl Future<Output = ()>,
) -> bool {
    let mut builder = auto::Builder::new(TokioExecutor::new()).http1_only();
    // HTTP/1 only, as before: an auto-detecting builder would first wait for enough bytes
    // to tell HTTP/2 apart, and that wait has no timeout.
    builder.http1().timer(TokioTimer::new()).header_read_timeout(config.header_read_timeout).keep_alive(true);
    let builder = Arc::new(builder);
    let max_connections = config.max_connections.clamp(1, Semaphore::MAX_PERMITS.min(u32::MAX as usize));
    let connections = Arc::new(Semaphore::new(max_connections));
    // Connections watch this to start their graceful shutdown.
    let (closing, closing_rx) = tokio::sync::watch::channel(false);
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let permit = tokio::select! {
            permit = connections.clone().acquire_owned() => permit.expect("never closed"),
            () = &mut shutdown => break,
        };
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    accept_error(e).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let router = router.clone();
        let builder = builder.clone();
        let mut closing = closing_rx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let service = hyper::service::service_fn(move |mut request: hyper::Request<Incoming>| {
                request.extensions_mut().insert(ConnectInfo(peer));
                router.clone().call(request)
            });
            let mut connection = std::pin::pin!(builder.serve_connection(TokioIo::new(stream), service));
            tokio::select! {
                result = connection.as_mut() => return log_connection_error(result),
                _ = closing.wait_for(|closing| *closing) => connection.as_mut().graceful_shutdown(),
            }
            log_connection_error(connection.await);
        });
    }
    drop(listener);
    let _ = closing.send(true);
    // Every connection holds a permit until it closes: all are back once all have closed.
    let all = max_connections as u32;
    tokio::time::timeout(config.drain_timeout, connections.acquire_many(all)).await.is_ok()
}

fn log_connection_error(result: Result<(), Box<dyn std::error::Error + Send + Sync>>) {
    if let Err(e) = result {
        tracing::trace!("connection closed with an error: {e}");
    }
}

/// As `axum::serve`: errors of one connection are skipped; others (out of file
/// descriptors) are logged and accepting pauses for a second.
async fn accept_error(e: std::io::Error) {
    use std::io::ErrorKind;
    if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset) {
        return;
    }
    tracing::error!("accept error: {e}");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn start(config: ServeConfig) -> (SocketAddr, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<bool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/", get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }))
            .route("/slow", get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, router, config, async {
            let _ = stopped.await;
        }));
        (addr, stop, server)
    }

    fn config(header_read_timeout: Duration, max_connections: usize) -> ServeConfig {
        ServeConfig { header_read_timeout, max_connections, drain_timeout: Duration::from_secs(5) }
    }

    async fn get_text(stream: &mut TcpStream, path: &str) -> String {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = vec![0; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    /// Reads until the server closes the connection; how long that took.
    async fn time_to_close(stream: &mut TcpStream) -> Duration {
        let start = std::time::Instant::now();
        let mut buf = [0; 1024];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return start.elapsed(),
                Ok(Ok(_)) => {}
                Err(_) => panic!("the connection stayed open"),
            }
        }
    }

    #[tokio::test]
    async fn slow_headers_are_cut_off() {
        let (addr, stop, server) = start(config(Duration::from_millis(200), 64)).await;
        // Slowloris: part of a request head, then nothing.
        let mut slow = TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"POST /render HTTP/1.1\r\nHost: x\r\nX-Slow: ").await.unwrap();
        // Fewer bytes than an HTTP/2 preface: must not hang telling the versions apart.
        let mut tiny = TcpStream::connect(addr).await.unwrap();
        tiny.write_all(b"G").await.unwrap();
        let mut silent = TcpStream::connect(addr).await.unwrap();
        for stream in [&mut slow, &mut tiny, &mut silent] {
            assert!(time_to_close(stream).await < Duration::from_secs(3));
        }
        // Normal requests are served, with keep-alive and the peer address.
        let mut client = TcpStream::connect(addr).await.unwrap();
        for _ in 0..2 {
            let response = get_text(&mut client, "/").await;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.ends_with("127.0.0.1"), "{response}");
        }
        stop.send(()).unwrap();
        assert!(server.await.unwrap());
    }

    #[tokio::test]
    async fn connections_are_capped() {
        let (addr, stop, server) = start(config(Duration::from_secs(30), 1)).await;
        let mut first = TcpStream::connect(addr).await.unwrap();
        assert!(get_text(&mut first, "/").await.starts_with("HTTP/1.1 200"));
        // The second waits in the backlog until the first closes.
        let mut second = TcpStream::connect(addr).await.unwrap();
        let request = second.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        request.await.unwrap();
        let mut buf = [0; 256];
        assert!(tokio::time::timeout(Duration::from_millis(200), second.read(&mut buf)).await.is_err());
        drop(first);
        let n = tokio::time::timeout(Duration::from_secs(5), second.read(&mut buf)).await.unwrap().unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
        stop.send(()).unwrap();
        assert!(server.await.unwrap());
    }

    #[tokio::test]
    async fn shutdown_finishes_requests_then_closes() {
        let (addr, stop, server) = start(config(Duration::from_secs(30), 64)).await;
        let mut idle = TcpStream::connect(addr).await.unwrap();
        assert!(get_text(&mut idle, "/").await.starts_with("HTTP/1.1 200"));
        let mut busy = TcpStream::connect(addr).await.unwrap();
        busy.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(()).unwrap();
        // The open request finishes; the idle keep-alive connection is closed.
        let mut buf = vec![0; 1024];
        let n = busy.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("done"));
        time_to_close(&mut idle).await;
        assert!(server.await.unwrap(), "drained in time");
        assert!(TcpStream::connect(addr).await.is_err(), "no longer accepting");
    }

    #[tokio::test]
    async fn drain_is_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new().route("/hang", get(std::future::pending::<&'static str>));
        let config = ServeConfig { drain_timeout: Duration::from_millis(200), ..config(Duration::from_secs(30), 8) };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, router, config, async {
            let _ = stopped.await;
        }));
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET /hang HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let start = std::time::Instant::now();
        stop.send(()).unwrap();
        assert!(!server.await.unwrap(), "a hanging request does not hold shutdown");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn connection_cap_follows_the_open_files_limit() {
        assert_eq!(default_max_connections(Some(1024)), 1024 - SPARE_FDS);
        assert_eq!(default_max_connections(Some(100)), 64);
        assert_eq!(default_max_connections(Some(u64::MAX)), MAX_CONNECTIONS_CEILING);
        assert_eq!(default_max_connections(None), MAX_CONNECTIONS_CEILING);
    }
}
