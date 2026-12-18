//! `zpl-server`: serves the rendering API. Listens on `ZPL_API_ADDR` (default
//! `127.0.0.1:3000`). API keys and usage reporting: see `zpl_http_api::billing`; render
//! concurrency and load shedding: see `zpl_http_api::admission`; logging and OpenTelemetry
//! export: see `zpl_http_api::telemetry`.

#[tokio::main]
async fn main() {
    let telemetry = zpl_http_api::telemetry::init();
    raise_open_files_limit();
    let addr = std::env::var("ZPL_API_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".to_string());

    let billing = zpl_http_api::billing::Billing::from_env().unwrap_or_else(|e| {
        tracing::error!("{e}");
        std::process::exit(1);
    });
    let (billing, publisher) = match billing {
        Some((billing, publisher)) => (Some(billing), publisher),
        None => {
            tracing::info!("API keys are off (ZPL_KEYS_PUBLIC_KEYS is not set)");
            (None, None)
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

    zpl_http_api::warm_up();

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap_or_else(|e| {
        tracing::error!("Failed to bind {addr}: {e}");
        std::process::exit(1);
    });
    tracing::info!("Listening on http://{addr}");

    let mut router =
        zpl_http_api::router_with_admission(&zpl_http_api::playground_dir(), billing, std::sync::Arc::new(admission));
    if telemetry.enabled() {
        router = router.layer(axum::middleware::from_fn(zpl_http_api::telemetry::trace_request));
    }
    // Stop accepting on SIGTERM and let open requests finish, but only for DRAIN_TIMEOUT:
    // a client holding a connection open must not keep the usage below from publishing
    // before Kubernetes kills the pod.
    let (signalled, on_signal) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(listener, router).with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = signalled.send(());
    });
    let drain_deadline = async move {
        match on_signal.await {
            Ok(()) => tokio::time::sleep(DRAIN_TIMEOUT).await,
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        result = std::future::IntoFuture::into_future(serve) => result.expect("server error"),
        () = drain_deadline => tracing::warn!(
            "requests still open {} s after the shutdown signal: closing them", DRAIN_TIMEOUT.as_secs()
        ),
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
#[cfg(unix)]
fn raise_open_files_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit/setrlimit only read and write the struct passed in.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            tracing::warn!("Could not read the open-files limit: {}", std::io::Error::last_os_error());
            return;
        }
        if limit.rlim_cur >= limit.rlim_max {
            return;
        }
        let soft = limit.rlim_cur;
        limit.rlim_cur = limit.rlim_max;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
            tracing::info!("Open-files limit raised from {soft} to {}", limit.rlim_max);
        } else {
            tracing::warn!("Could not raise the open-files limit from {soft}: {}", std::io::Error::last_os_error());
        }
    }
}

#[cfg(not(unix))]
fn raise_open_files_limit() {}
