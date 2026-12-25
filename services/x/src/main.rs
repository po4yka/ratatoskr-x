//! The `ratatoskr-x` service binary: configuration, telemetry, database, admin listener and the
//! supervised tasks.
//!
//! The admin listener answers whether or not the broker does. The tasks of the bus start with the
//! first connection. A task that stops withdraws readiness and starts again; it never ends the
//! process.

use std::future::IntoFuture as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use ratatoskr_service_runtime::{Component, Readiness, Supervisor, connect_when_up};
use ratatoskr_x::bootstrap::BootstrapError;
use ratatoskr_x::bus::{connect_bus, spawn_bus_tasks, spawn_outbox_upkeep};
use tokio_util::sync::CancellationToken;
use x_budget::gate::SystemClock;
use x_core::config::{BusConfig, XConfig};
use x_http::admin::{RuntimeState, admin_router};
use x_persistence::database::Database;
use x_persistence::removal_acknowledgement::ResendPolicy;
use x_sync::{AppBearerResolver, CapturePolicy, PublicCaptureWorker};

/// How long the listener and the tasks get to finish after the shutdown started. It is longer than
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

/// Loads configuration, starts telemetry and the database, serves the admin router beside the
/// supervised tasks, and drains on SIGINT or SIGTERM. Every failure returns through one typed path.
///
/// # Errors
/// Returns the failing subsystem's typed error; the caller maps it to an exit status.
async fn run() -> Result<(), BootstrapError> {
    let config = x_core::config::load()?;
    // The service always runs a broker consumer, so it must also be able to finish the work: no
    // credential, no start (CONTRACTS.md S02 rule 5).
    let bearer_token = read_bearer_token(config.require_public_capture_token_path()?)?;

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
    let worker = capture_worker(&config, &database, &bearer_token)?;
    let listener = tokio::net::TcpListener::bind(&config.admin.listen_addr)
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
    tracing::info!(addr = %config.admin.listen_addr, "the admin listener is bound");

    let app = admin_router(Arc::clone(&state), move || render_handle.render());
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future();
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

/// Builds the worker that resolves queued captures through the app-only API.
fn capture_worker(
    config: &XConfig,
    database: &Database,
    bearer_token: &str,
) -> Result<PublicCaptureWorker, BootstrapError> {
    // Read once; `x_core::config` already checked that the file exists and holds a certificate.
    let extra_ca = config
        .public_capture
        .extra_ca_file
        .as_deref()
        .map(std::fs::read)
        .transpose()
        .map_err(BootstrapError::ExtraCa)?;
    let resolver = AppBearerResolver::new(
        &config.public_capture.api_base_url,
        bearer_token,
        extra_ca.as_deref(),
    )
    .map_err(|error| BootstrapError::PublicCapture(error.to_string()))?;
    Ok(PublicCaptureWorker::new(
        database.clone(),
        Arc::new(resolver),
        Arc::new(SystemClock),
        CapturePolicy::new(
            config.public_capture.max_attempts,
            config.public_capture.batch_size,
        ),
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
