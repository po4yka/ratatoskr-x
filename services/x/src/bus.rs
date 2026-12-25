//! The bus side of the service on `ratatoskr-service-runtime`: the connection of the X identity,
//! its three durables and the supervised tasks that use them (XR-021 CONTRACTS.md S04 and R3-01).
//!
//! Edge provisions the durables. The consumer of the crate compares each with its specification at
//! every start and never creates or changes one.

use std::time::Duration;

use ratatoskr_service_runtime::{ConsumerSpec, NatsPublisher, Supervisor};
use x_capture::BrowserCaptureHandler;
use x_core::config::BusConfig;
use x_persistence::database::Database;
use x_persistence::outbox;
use x_persistence::removal_acknowledgement::ResendPolicy;
use x_sync::ExtractorReportHandler;

use crate::deletion_acks::{DeletionAckHandler, register_metrics};

/// The inbox prefix of the X identity: the one subject tree its stanza in the deployed ACL lets it
/// subscribe to (`subscribe.allow = ["_INBOX_x.>"]`). Every `JetStream` reply reaches the service on
/// a subject under it, so a connection without the prefix never receives one.
pub const INBOX_PREFIX: &str = "_INBOX_x";

/// The durable of the operation reports.
pub const REPORTS_DURABLE: &str = "ratatoskr_x_extractor_reports";
/// The subject on which every service reports its operations.
pub const REPORTS_SUBJECT: &str = "evt.platform.operation.reported.v1";
/// The durable of Knowledge's deletion acknowledgements.
pub const ACKS_DURABLE: &str = "ratatoskr_x_deletion_acks";
/// The subject of the acknowledgements.
pub const ACKS_SUBJECT: &str = "evt.knowledge.deletion.acknowledged.v1";

/// The acknowledgement wait that Edge provisions for the three durables.
const ACK_WAIT: Duration = Duration::from_secs(30);

/// The connection cannot be opened. The text holds no part of the seed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectError {
    /// The configured `NKey` seed file could not be read.
    #[error("the NATS credential could not be read")]
    Credential(#[source] std::io::Error),
    /// The broker cannot be reached or refuses the identity.
    #[error("the broker cannot be reached")]
    Server(#[from] async_nats::ConnectError),
}

/// Reads the `NKey` seed named by the configuration and opens the broker connection.
///
/// # Errors
/// [`ConnectError`] when the seed file cannot be read or the broker refuses the connection.
pub async fn connect_bus(config: &BusConfig) -> Result<async_nats::Client, ConnectError> {
    let seed = tokio::fs::read_to_string(&config.nkey_seed_path)
        .await
        .map_err(ConnectError::Credential)?;
    Ok(
        async_nats::ConnectOptions::with_nkey(seed.trim().to_owned())
            .custom_inbox_prefix(INBOX_PREFIX)
            .connect(&config.url)
            .await?,
    )
}

/// Starts the task that queues due removals again, refreshes the outbox gauges and deletes old
/// rows. It needs no broker.
pub fn spawn_outbox_upkeep(tasks: &mut Supervisor, database: &Database, resend: ResendPolicy) {
    let database = database.clone();
    tasks.spawn("outbox_upkeep", move |attempt| {
        outbox::keep_up(database.clone(), resend, attempt)
    });
}

/// Starts the relay and the consumers of the three durables over `client`.
///
/// # Errors
/// `sqlx::Error` when the schema name is refused, which the tests rule out.
pub fn spawn_bus_tasks(
    tasks: &mut Supervisor,
    client: &async_nats::Client,
    database: &Database,
    config: &BusConfig,
) -> Result<(), sqlx::Error> {
    register_metrics();
    tasks.spawn_relay(outbox::relay(database, NatsPublisher::new(client.clone()))?);
    let (commands, events) = (&config.stream_name, &config.events_stream_name);
    let spec = |stream: &str, durable: &str, subject: &str| {
        ConsumerSpec::new(stream, durable, [subject], ACK_WAIT)
    };
    tasks.spawn_consumer(
        client.clone(),
        spec(commands, &config.consumer_name, x_capture::COMMAND_SUBJECT),
        outbox::processor(database, &config.consumer_name, BrowserCaptureHandler)?,
    );
    tasks.spawn_consumer(
        client.clone(),
        spec(events, REPORTS_DURABLE, REPORTS_SUBJECT),
        outbox::processor(database, REPORTS_DURABLE, ExtractorReportHandler)?,
    );
    tasks.spawn_consumer(
        client.clone(),
        spec(events, ACKS_DURABLE, ACKS_SUBJECT),
        outbox::processor(database, ACKS_DURABLE, DeletionAckHandler)?,
    );
    Ok(())
}
