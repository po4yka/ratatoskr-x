//! Explicit browser-capture command validation for the X bounded context.

use chrono::{DateTime, Utc};
use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_identifiers::{CommandId, EntityRef, EventId, OperationId, UserId};
use ratatoskr_operation_contracts::OperationReported;
use ratatoskr_service_runtime::{BoxError, Handler, Incoming, Outcome};
use ratatoskr_social_contracts::{
    AcquisitionMethod, SavedAuthority, SocialCaptureProvider, SocialCaptureRequested,
    SocialContractError, SourceUnavailability, queued_report, report_envelope, unavailable_report,
};
use sqlx::{PgConnection, PgTransaction};
use x_persistence::outbox::{OutboxError, enqueue_event};

/// The producer name every X operation report carries.
const REPORT_PRODUCER: &str = "ratatoskr-x";

/// The only `JetStream` subject the X browser-capture consumer may receive.
pub const COMMAND_SUBJECT: &str = "cmd.x.capture.requested.v1";

/// Validates one Platform command before the X persistence boundary.
///
/// A command without a tenant names no owner, so it is a poison command: the explicit lane is
/// owner-scoped and has nobody to attribute the capture to.
///
/// # Errors
///
/// Returns [`CaptureCommandError`] when the payload, provider, or closed provenance is invalid.
pub fn validate_browser_capture(command: &CommandEnvelope) -> Result<(), CaptureCommandError> {
    let capture = command
        .payload_as::<SocialCaptureRequested>()
        .map_err(|_| CaptureCommandError::InvalidPayload)?;
    if capture.provider != SocialCaptureProvider::X {
        return Err(CaptureCommandError::WrongProvider);
    }
    if capture.acquisition != AcquisitionMethod::BrowserExtension
        || capture.saved_authority != SavedAuthority::ExplicitUserCapture
    {
        return Err(CaptureCommandError::InvalidProvenance);
    }
    if command.tenant_id.is_none() {
        return Err(CaptureCommandError::MissingTenant);
    }
    Ok(())
}

/// The hosts whose status permalinks Platform accepts for X.
const STATUS_HOSTS: [&str; 6] = [
    "x.com",
    "www.x.com",
    "mobile.x.com",
    "twitter.com",
    "www.twitter.com",
    "mobile.twitter.com",
];

/// The status id a permalink names, when it is a status permalink on one of the six hosts
/// Platform accepts (`x.com`, `twitter.com` and their `www.` and `mobile.` forms).
///
/// The id is returned only when it is 1 to 19 decimal digits, the range the schema admits.
#[must_use]
pub fn status_id_from_permalink(permalink: &str) -> Option<&str> {
    let (scheme, rest) = permalink.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let (host, path) = rest.split_once('/')?;
    if !STATUS_HOSTS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
    {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let mut segments = path.split('/');
    segments.find(|segment| matches!(*segment, "status" | "statuses"))?;
    let id = segments.next()?;
    (matches!(id.len(), 1..=19) && id.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

/// Applies each capture command of the durable, in one transaction with its inbox row.
#[derive(Debug, Clone, Copy)]
pub struct BrowserCaptureHandler;

impl Handler for BrowserCaptureHandler {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let applied = match CommandEnvelope::from_json(&message.payload) {
            Ok(command) => persist_browser_capture(transaction, &command).await,
            Err(_) => Err(CaptureCommandError::InvalidPayload.into()),
        };
        match applied {
            Ok(true) => Ok(Outcome::Applied),
            Ok(false) => Ok(Outcome::Skipped),
            Err(error) if error.is_permanent() => {
                tracing::warn!(%error, "refusing a social capture command");
                Ok(Outcome::Rejected)
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// Stores the owner-scoped capture of one command and queues its operation report: `queued` for a
/// capture that the resolution worker will pick up, or a terminal `failed` report for a permalink
/// that names no status (so the operation never hangs).
///
/// Returns `false` when the capture of this command exists already. The inbox forgets a command
/// after 8 days, and the capture keeps its identity for longer.
///
/// # Errors
///
/// Returns [`DeliveryError`] when the command is invalid or a statement fails.
async fn persist_browser_capture(
    connection: &mut PgConnection,
    command: &CommandEnvelope,
) -> Result<bool, DeliveryError> {
    validate_browser_capture(command)?;
    let capture = command
        .payload_as::<SocialCaptureRequested>()
        .map_err(|_| CaptureCommandError::InvalidPayload)?;
    let owner = command
        .tenant_id
        .ok_or(CaptureCommandError::MissingTenant)?
        .user_id();
    let captured_at: DateTime<Utc> = capture
        .captured_at
        .to_wire()
        .parse()
        .map_err(|_| DeliveryError::InvalidTimestamp)?;
    let capture_id = uuid::Uuid::now_v7();
    let provider_post_id = status_id_from_permalink(capture.original_permalink.as_str());
    let report = match provider_post_id {
        Some(_) => queued_report(capture.operation_id)?,
        None => unavailable_report(capture.operation_id, SourceUnavailability::Inaccessible)?,
    };
    let stored = sqlx::query(
        "insert into x_archive.explicit_captures \
         (capture_id, command_id, operation_id, owner, provider_post_id, original_permalink, \
          captured_at, acquisition, saved_authority, status, reported_at) \
         values ($1, $2, $3, $4, $5, $6, $7, 'browser_extension', 'explicit_user_capture', $8, \
                 case when $5::text is null then now() end) \
         on conflict (command_id) do nothing",
    )
    .bind(capture_id)
    .bind(command.command_id.to_string())
    .bind(capture.operation_id.0)
    .bind(owner.0)
    .bind(provider_post_id)
    .bind(capture.original_permalink.as_str())
    .bind(captured_at)
    .bind(if provider_post_id.is_some() {
        "accepted"
    } else {
        "unavailable"
    })
    .execute(&mut *connection)
    .await
    .map_err(DeliveryError::Persistence)?;
    if stored.rows_affected() == 0 {
        return Ok(false);
    }
    queue_report(
        connection,
        ReportFacts {
            owner,
            operation: capture.operation_id,
            capture_id,
            command_id: command.command_id,
        },
        &report,
    )
    .await?;
    Ok(true)
}

/// What identifies the operation report of one capture.
struct ReportFacts {
    owner: UserId,
    operation: OperationId,
    capture_id: uuid::Uuid,
    command_id: CommandId,
}

/// Queues the complete `platform.operation.reported.v1` envelope for `report`.
async fn queue_report(
    connection: &mut PgConnection,
    facts: ReportFacts,
    report: &OperationReported,
) -> Result<(), DeliveryError> {
    let aggregate = EntityRef::parse(&format!("capture:{}", facts.capture_id))
        .map_err(|_| DeliveryError::InvalidIdentifier)?;
    let envelope = report_envelope(
        REPORT_PRODUCER,
        facts.owner,
        facts.operation,
        aggregate,
        facts.command_id,
        EventId::new_v7(),
        report,
    )?;
    enqueue_event(connection, &envelope).await?;
    Ok(())
}

/// Why a browser social-capture command cannot enter the X bounded context.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CaptureCommandError {
    /// The command payload does not use the published social capture grammar.
    #[error("the command payload is not a social browser capture")]
    InvalidPayload,
    /// The command's provenance is not the explicit browser-capture lane.
    #[error("the social capture provenance is not an explicit browser capture")]
    InvalidProvenance,
    /// The command does not belong to X.
    #[error("the social capture command is not owned by X")]
    WrongProvider,
    /// The command names no tenant, so no owner can be attributed.
    #[error("the social capture command names no tenant")]
    MissingTenant,
}

/// Why a command could not be durably accepted by the X owner.
#[derive(Debug, thiserror::Error)]
enum DeliveryError {
    /// The command is not a valid X browser capture.
    #[error(transparent)]
    Command(#[from] CaptureCommandError),
    /// The X-owned transaction could not complete.
    #[error("the X browser capture could not be persisted")]
    Persistence(#[source] sqlx::Error),
    /// A contract timestamp failed conversion to the database representation.
    #[error("the X browser capture timestamp is invalid")]
    InvalidTimestamp,
    /// A locally minted identifier failed its contract grammar.
    #[error("the X browser capture identifier is invalid")]
    InvalidIdentifier,
    /// The operation report could not be built.
    #[error("the X browser capture report cannot be built")]
    Report(#[from] SocialContractError),
    /// The operation report could not be queued.
    #[error("the X browser capture report cannot be queued")]
    Outbox(#[from] OutboxError),
}

impl DeliveryError {
    /// Whether redelivery can never change the outcome: the command itself is unacceptable.
    fn is_permanent(&self) -> bool {
        matches!(self, Self::Command(_) | Self::InvalidTimestamp)
    }
}
