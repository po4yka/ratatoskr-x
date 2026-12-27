//! The `ratatoskr-x` service binary: configuration, telemetry, database, the admin and the product
//! listener and the supervised tasks.
//!
//! Both listeners answer whether or not the broker does. The tasks of the bus start with the
//! first connection. A task that stops withdraws readiness and starts again; it never ends the
//! process.

use std::future::IntoFuture as _;
use std::io;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use ratatoskr_service_runtime::{Component, Readiness, Supervisor, connect_when_up};
use ratatoskr_x::bootstrap::BootstrapError;
use ratatoskr_x::bus::{connect_bus, spawn_bus_tasks, spawn_outbox_upkeep};
use ratatoskr_x::read_api::product_router;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use x_budget::gate::SystemClock;
use x_budget::spend::{ResourcePrices, Spend, SpendGate};
use x_core::config::{BusConfig, LiveBookmarkLimits, XConfig};
use x_http::admin::{RuntimeState, admin_router};
use x_persistence::database::Database;
use x_persistence::removal_acknowledgement::ResendPolicy;
use x_sync::{AppBearerResolver, CapturePolicy, PublicCaptureWorker, PublicReader};

/// How long the listeners and the tasks get to finish after the shutdown started. It is longer than
/// the 10 s of one call to the X API, so a paid answer is still stored.
const SHUTDOWN_WINDOW: Duration = Duration::from_secs(15);

/// Reads the app-only bearer token file; the token is never logged.
fn read_bearer_token(path: &str) -> Result<String, BootstrapError> {
    let token = std::fs::read_to_string(path).map_err(BootstrapError::BearerToken)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(BootstrapError::BearerTokenEmpty);
    }
    Ok(token.to_owned())
}

/// Loads configuration, starts telemetry and the database, serves the two listeners beside the
/// supervised tasks, and drains on SIGINT or SIGTERM. Every failure returns through one typed path.
///
/// # Errors
/// Returns the failing subsystem's typed error; the caller maps it to an exit status.
async fn run() -> Result<(), BootstrapError> {
    let config = x_core::config::load()?;
    // A wrong key stops the start. No key at all does not: a link is then preserved without a text.
    let reads = config
        .paid_capture_reads()?
        .map(|reads| Ok((read_bearer_token(&reads.bearer_token_path)?, reads.limits)))
        .transpose()
        .map_err(|error: BootstrapError| error)?;
    let reads_links = reads.is_some();

    let telemetry = x_telemetry::build(config.telemetry.log_format, &config.telemetry.log_filter)?;
    let render_handle = telemetry.metrics_handle.clone();
    let guard = telemetry.install()?;
    tracing::info!(
        service = x_core::identity::SERVICE_NAME,
        version = x_core::identity::VERSION,
        git_sha = x_core::identity::GIT_SHA,
        "starting"
    );

    let database = Database::connect(&config.database.url, config.database.max_connections).await?;
    database.apply_schema().await?;
    let worker = capture_worker(&config, &database, reads)?;
    let listener = TcpListener::bind(&config.admin.listen_addr)
        .await
        .map_err(BootstrapError::Listener)?;
    let product_listener = TcpListener::bind(&config.api.listen_addr)
        .await
        .map_err(BootstrapError::Listener)?;

    let readiness = Readiness::new();
    let bus = readiness.component("bus");
    let state = Arc::new(RuntimeState::new(readiness.clone()));
    let stop = CancellationToken::new();
    let mut tasks = Supervisor::new(readiness, stop.clone());
    let resend = ResendPolicy::new(
        Duration::from_secs(config.tombstone.resend_after_seconds),
        Duration::from_secs(config.tombstone.resend_cap_seconds),
    );
    spawn_outbox_upkeep(&mut tasks, &database, resend);
    let interval = Duration::from_secs(config.public_capture.poll_interval_seconds);
    tasks.spawn("public_capture", move |attempt| {
        let worker = worker.clone();
        async move { worker.keep_resolving(interval, attempt).await }
    });
    state.mark_started();
    tracing::info!(
        admin = %config.admin.listen_addr,
        api = %config.api.listen_addr,
        "the listeners are bound"
    );

    let admin = admin_router(Arc::clone(&state), move || render_handle.render());
    let product = product_router(database.clone(), reads_links);
    let server = serve([(listener, admin), (product_listener, product)], &stop);
    tokio::pin!(server);
    let stopped = tokio::select! {
        result = &mut server => result.map_err(BootstrapError::Listener),
        () = wait_for_signal() => Ok(()),
        Err(error) = run_bus_tasks(&mut tasks, &config.bus, &database, &bus, &stop) => {
            Err(BootstrapError::Bus(error))
        }
    };
    // Readiness fails at once. The listener finishes its open requests and each task its unit of
    // work within one window.
    state.begin_drain();
    tracing::info!("shutdown started");
    stop.cancel();
    let drained = tasks.drain(SHUTDOWN_WINDOW);
    if stopped.is_ok() {
        let (closed, drained) =
            tokio::join!(tokio::time::timeout(SHUTDOWN_WINDOW, server), drained);
        closed
            .map_err(|_elapsed| BootstrapError::ListenerOpen)?
            .map_err(BootstrapError::Listener)?;
        drained?;
    } else {
        // The first failure is the one to report.
        let _ = drained.await;
    }
    stopped?;
    guard.shutdown();
    tracing::info!("shutdown complete");
    Ok(())
}

/// Serves both routers until `stop`, and then each open request to its end.
async fn serve(
    [(admin, admin_router), (product, product_router)]: [(TcpListener, Router); 2],
    stop: &CancellationToken,
) -> io::Result<()> {
    let admin = axum::serve(admin, admin_router)
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future();
    // One product route answers only callers on this host, so it needs the address of the peer.
    let product_router = product_router.into_make_service_with_connect_info::<SocketAddr>();
    let product = axum::serve(product, product_router)
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future();
    tokio::try_join!(admin, product).map(|_| ())
}

/// Builds the worker that finishes queued captures, with the paid reader when `reads` holds the
/// bearer token and the limits for it.
fn capture_worker(
    config: &XConfig,
    database: &Database,
    reads: Option<(String, LiveBookmarkLimits)>,
) -> Result<PublicCaptureWorker, BootstrapError> {
    let capture = &config.public_capture;
    let reader = if let Some((bearer_token, limits)) = reads {
        // Read once; `x_core::config` already checked that the file exists and holds a
        // certificate.
        let extra_ca = capture
            .extra_ca_file
            .as_deref()
            .map(std::fs::read)
            .transpose()
            .map_err(BootstrapError::ExtraCa)?;
        let resolver =
            AppBearerResolver::new(&capture.api_base_url, &bearer_token, extra_ca.as_deref())
                .map_err(|error| BootstrapError::PublicCapture(error.to_string()))?;
        let limit = Spend {
            posts: i64::from(limits.daily_posts),
            cost_microusd: i64::from(limits.daily_cost_microusd),
        };
        let prices = ResourcePrices {
            post_microusd: limits.post_price_microusd,
            user_microusd: limits.user_price_microusd,
            media_microusd: None,
        };
        let spend = SpendGate::new(database.clone(), limit, Arc::new(SystemClock));
        Some(PublicReader::new(Arc::new(resolver), spend, prices)?)
    } else {
        tracing::info!(
            "no bearer token is configured: a captured link without a text stays without one"
        );
        None
    };
    Ok(PublicCaptureWorker::new(
        database.clone(),
        reader,
        Arc::new(SystemClock),
        CapturePolicy::new(capture.max_attempts, capture.batch_size),
    ))
}

/// Connects to the broker when it is up and starts the relay and the consumers, then waits for the
/// shutdown. Until then `component` reports `disconnected`.
async fn run_bus_tasks(
    tasks: &mut Supervisor,
    config: &BusConfig,
    database: &Database,
    component: &Component,
    stop: &CancellationToken,
) -> Result<(), sqlx::Error> {
    let connected = connect_when_up(component, stop, || Box::pin(connect_bus(config))).await;
    if let Some(client) = connected {
        spawn_bus_tasks(tasks, &client, database, config)?;
    }
    stop.cancelled().await;
    Ok(())
}

/// Resolves on SIGINT or SIGTERM.
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            () = terminate() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Resolves when SIGTERM arrives.
#[cfg(unix)]
async fn terminate() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut stream) => {
            stream.recv().await;
        }
        Err(_) => std::future::pending::<()>().await,
    }
}

/// Runs the async runtime and maps the outcome onto a process exit status.
fn main() -> ExitCode {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Err(_) => ExitCode::FAILURE,
        Ok(runtime) => match runtime.block_on(run()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("ratatoskr-x: {}", error.report());
                ExitCode::from(error.exit_code())
            }
        },
    }
}
