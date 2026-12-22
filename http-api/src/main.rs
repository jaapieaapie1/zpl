//! `zpl-server`: serves the rendering API. Listens on `ZPL_API_ADDR` (default
//! `127.0.0.1:3000`), and gRPC on `ZPL_GRPC_ADDR` when set (see `zpl_http_api::grpc`); both
//! share API keys, rate limits and render slots. API keys and usage reporting: see
//! `zpl_http_api::billing`; render concurrency and load shedding: see
//! `zpl_http_api::admission`; logging and OpenTelemetry export: see
//! `zpl_http_api::telemetry`.

#[tokio::main]
async fn main() {
    let telemetry = zpl_http_api::telemetry::init();
    let open_files_limit = raise_open_files_limit();
    let addr = std::env::var("ZPL_API_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".to_string());

    let billing = zpl_http_api::billing::Billing::from_env().unwrap_or_else(|e| {
        tracing::error!("{e}");
        std::process::exit(1);
    });
    let (billing, publisher, first_revocations) = match billing {
        Some(setup) => (Some(setup.billing), setup.publisher, setup.first_revocations),
        None => {
            tracing::info!("API keys are off (ZPL_KEYS_PUBLIC_KEYS is not set)");
            (None, None, None)
        }
    };

    let admission = zpl_http_api::admission::Admission::from_env().unwrap_or_else(|e| {
        tracing::error!("{e}");
        std::process::exit(1);
    });
    tracing::info!(
        "Rendering {} at once; up to {} requests wait, each at most {} ms",
        admission.concurrency(),
        admission.max_queue(),
        admission.max_wait().as_millis()
    );

    let serve_config = zpl_http_api::server::ServeConfig::from_env(open_files_limit, DRAIN_TIMEOUT)
        .unwrap_or_else(|e| {
            tracing::error!("{e}");
            std::process::exit(1);
        });

    let grpc_addr = zpl_http_api::grpc::addr_from_env().unwrap_or_else(|e| {
        tracing::error!("{e}");
        std::process::exit(1);
    });

    // Warm up while the first revocation list loads (that runs on another worker).
    zpl_http_api::warm_up();
    // Start with the revocation list in force when the console answers in time; without
    // it, serve anyway (unbilled until a list loads). Nothing listens until then, so
    // readiness probes only pass after this.
    if let Some(first) = first_revocations {
        zpl_http_api::billing::wait_for_first_revocations(first, zpl_http_api::billing::FIRST_FETCH_WAIT).await;
    }

    let listener = bind(&addr).await;
    tracing::info!(
        "Listening on http://{addr} (at most {} connections, request heads within {} s)",
        serve_config.max_connections,
        serve_config.header_read_timeout.as_secs()
    );

    let grpc_listener = match grpc_addr {
        Some(grpc_addr) => {
            let listener = bind(&grpc_addr.to_string()).await;
            tracing::info!("Serving gRPC (h2c) on {grpc_addr}");
            Some(listener)
        }
        None => None,
    };

    let admission = std::sync::Arc::new(admission);
    let grpc = grpc_listener
        .map(|listener| tokio::spawn(serve_grpc(listener, billing.clone(), admission.clone(), telemetry.enabled())));
    let mut router = zpl_http_api::router_with_admission(&zpl_http_api::playground_dir(), billing, admission);
    if telemetry.enabled() {
        router = router.layer(axum::middleware::from_fn(zpl_http_api::telemetry::trace_request));
    }
    // Stop accepting on SIGTERM and let open requests finish, but only for DRAIN_TIMEOUT:
    // a client holding a connection open must not keep the usage below from publishing
    // before Kubernetes kills the pod.
    if !zpl_http_api::server::serve(listener, router, serve_config, shutdown_signal()).await {
        tracing::warn!("requests still open {} s after the shutdown signal: closing them", DRAIN_TIMEOUT.as_secs());
    }
    // Drains alongside HTTP, from the same signal.
    if let Some(grpc) = grpc
        && let Err(e) = grpc.await
    {
        tracing::error!("gRPC server task failed: {e}");
    }

    // Publish the usage still adding up, then flush telemetry, all within the shutdown
    // grace period (45 s in Kubernetes, 10 s of it in preStop): drain, publish and telemetry
    // take at most 10 + 17 + 6 s of the 35 s left after SIGTERM.
    if let Some(publisher) = publisher {
        publisher.finish(PUBLISH_TIMEOUT).await;
    }
    if tokio::time::timeout(TELEMETRY_TIMEOUT, telemetry.shutdown()).await.is_err() {
        tracing::warn!("telemetry export did not finish within {} s", TELEMETRY_TIMEOUT.as_secs());
    }
    // Renders cut off by the drain deadline may still run on blocking threads; the runtime
    // would wait for them on the way out, so exit now.
    std::process::exit(0);
}

async fn bind(addr: &str) -> tokio::net::TcpListener {
    tokio::net::TcpListener::bind(addr).await.unwrap_or_else(|e| {
        tracing::error!("Failed to bind {addr}: {e}");
        std::process::exit(1);
    })
}

/// Serves gRPC until the shutdown signal, then drains for at most [`DRAIN_TIMEOUT`], like
/// the HTTP server next to it.
async fn serve_grpc(
    listener: tokio::net::TcpListener,
    billing: Option<std::sync::Arc<zpl_http_api::billing::Billing>>,
    admission: std::sync::Arc<zpl_http_api::admission::Admission>,
    traced: bool,
) {
    let drained = async {
        shutdown_signal().await;
        tokio::time::sleep(DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        result = zpl_http_api::grpc::serve(listener, billing, admission, traced, shutdown_signal()) => {
            if let Err(e) = result {
                tracing::error!("gRPC server error: {e}");
            }
        }
        () = drained => {
            tracing::warn!("gRPC calls still open {} s after the shutdown signal: closing them", DRAIN_TIMEOUT.as_secs());
        }
    }
}

/// How long open requests may finish after the shutdown signal.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long publishing the remaining usage may take at shutdown.
const PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// How long flushing telemetry may take at shutdown.
const TELEMETRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// Resolves on Ctrl-C or, on Unix, SIGTERM (what Kubernetes and Docker send on stop).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// Every connection is a file descriptor, and containers start with a soft limit of 1024
/// open files. Under load (ingress keep-alive pools plus new connections) the server
/// reached it: accept() failed with "too many open files", so new connections, the
/// health checks included, hung while CPU sat idle. Raise the soft limit to the hard one.
/// Returns the soft limit in force afterwards, when known (`None` also for unlimited).
#[cfg(unix)]
fn raise_open_files_limit() -> Option<u64> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // rlim_t is u64 on the targets built for, but not on every Unix.
    #[allow(clippy::unnecessary_cast)]
    let known = |n: libc::rlim_t| (n != libc::RLIM_INFINITY).then_some(n as u64);
    // SAFETY: getrlimit/setrlimit only read and write the struct passed in.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            tracing::warn!("Could not read the open-files limit: {}", std::io::Error::last_os_error());
            return None;
        }
        if limit.rlim_cur >= limit.rlim_max {
            return known(limit.rlim_cur);
        }
        let soft = limit.rlim_cur;
        limit.rlim_cur = limit.rlim_max;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
            tracing::info!("Open-files limit raised from {soft} to {}", limit.rlim_max);
            known(limit.rlim_max)
        } else {
            tracing::warn!("Could not raise the open-files limit from {soft}: {}", std::io::Error::last_os_error());
            known(soft)
        }
    }
}

#[cfg(not(unix))]
fn raise_open_files_limit() -> Option<u64> {
    None
}
