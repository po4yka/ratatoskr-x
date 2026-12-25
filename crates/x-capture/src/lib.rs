//! Explicit capture command validation for the X bounded context.

use chrono::{DateTime, Utc};
use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_identifiers::{UserId, WireTimestamp};
use ratatoskr_service_runtime::{BoxError, Handler, Incoming, Outcome};
use ratatoskr_social_contracts::{
    AcquisitionMethod, SavedAuthority, SocialCaptureProvider, SocialCaptureRequested,
};
use sqlx::PgTransaction;
use x_sync::{CaptureMethod, CaptureRequest, PublicCaptureError, accept_capture, refuse_capture};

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
    let (_, capture) = owned_capture(command)?;
    capture_method(&capture).map(|_| ())
}

/// The payload of a capture command for X and the owner that it names.
fn owned_capture(
    command: &CommandEnvelope,
) -> Result<(UserId, SocialCaptureRequested), CaptureCommandError> {
    let capture = command
        .payload_as::<SocialCaptureRequested>()
        .map_err(|_| CaptureCommandError::InvalidPayload)?;
    if capture.provider != SocialCaptureProvider::X {
        return Err(CaptureCommandError::WrongProvider);
    }
    let owner = command
        .tenant_id
        .ok_or(CaptureCommandError::MissingTenant)?
        .user_id();
    Ok((owner, capture))
}

/// The two ways in which Platform sends an explicit capture.
fn capture_method(capture: &SocialCaptureRequested) -> Result<CaptureMethod, CaptureCommandError> {
    if capture.saved_authority != SavedAuthority::ExplicitUserCapture {
        return Err(CaptureCommandError::InvalidProvenance);
    }
    match capture.acquisition {
        AcquisitionMethod::BrowserExtension => Ok(CaptureMethod::BrowserExtension),
        AcquisitionMethod::SentLink => Ok(CaptureMethod::SentLink),
        _ => Err(CaptureCommandError::InvalidProvenance),
    }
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
    status_address(permalink).map(|(id, _)| id)
}

/// The status id of a permalink and the handle in front of it, when that is one.
fn status_address(permalink: &str) -> Option<(&str, Option<&str>)> {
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
    let mut segments = path.split('/').peekable();
    // `/i/status/<id>` and `/i/web/status/<id>` name no author.
    let handle = segments
        .peek()
        .copied()
        .filter(|segment| *segment != "i" && is_handle(segment));
    segments.find(|segment| matches!(*segment, "status" | "statuses"))?;
    let id = segments.next()?;
    let is_id = matches!(id.len(), 1..=19) && id.bytes().all(|byte| byte.is_ascii_digit());
    is_id.then_some((id, handle))
}

/// A handle has 1 to 15 letters, digits and underscores.
fn is_handle(segment: &str) -> bool {
    matches!(segment.len(), 1..=15)
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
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
        match apply(transaction, message).await {
            Ok(true) => Ok(Outcome::Applied),
            Ok(false) => Ok(Outcome::Skipped),
            Err(DeliveryError::Command(error)) => {
                tracing::warn!(%error, "refusing a social capture command");
                Ok(Outcome::Rejected)
            }
            Err(DeliveryError::Capture(error)) => Err(error.into()),
        }
    }
}

/// Stores the owner-scoped capture of one command and answers its operation, see
/// [`accept_capture`]. Returns `false` when the capture of this command exists already: the inbox
/// forgets a command after 8 days, and the capture keeps its identity for longer.
///
/// A command whose owner and operation are known never leaves that operation open, so one that
/// this lane cannot map reports `failed` before it is refused.
async fn apply(
    transaction: &mut PgTransaction<'_>,
    message: &Incoming,
) -> Result<bool, DeliveryError> {
    let command = CommandEnvelope::from_json(&message.payload)
        .map_err(|_| CaptureCommandError::InvalidPayload)?;
    let (owner, capture) = owned_capture(&command)?;
    let now = Utc::now();
    let mapped = capture_method(&capture).and_then(|method| {
        let times = (instant(&capture.captured_at)?, instant(&command.issued_at)?);
        Ok((method, times))
    });
    let (method, (captured_at, issued_at)) = match mapped {
        Ok(mapped) => mapped,
        Err(error) => {
            let operation = capture.operation_id;
            refuse_capture(transaction, command.command_id, operation, owner).await?;
            return Err(error.into());
        }
    };
    let (post, handle) = status_address(capture.original_permalink.as_str()).unzip();
    let request = CaptureRequest {
        command_id: command.command_id,
        operation_id: capture.operation_id,
        owner,
        provider_post_id: post.map(ToOwned::to_owned),
        author_handle: handle.flatten().map(ToOwned::to_owned),
        original_permalink: capture.original_permalink.as_str().to_owned(),
        method,
        captured_at,
        issued_at,
        text: capture.text.map(|text| text.as_str().to_owned()),
    };
    Ok(accept_capture(transaction, &request, now).await?)
}

/// A time of the contract as the database keeps it.
fn instant(value: &WireTimestamp) -> Result<DateTime<Utc>, CaptureCommandError> {
    value
        .to_wire()
        .parse()
        .map_err(|_| CaptureCommandError::InvalidPayload)
}

/// Why a browser social-capture command cannot enter the X bounded context.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CaptureCommandError {
    /// The command payload does not use the published social capture grammar.
    #[error("the command payload is not a social capture")]
    InvalidPayload,
    /// The command's provenance is not the explicit capture lane.
    #[error("the social capture provenance is not an explicit capture")]
    InvalidProvenance,
    /// The command does not belong to X.
    #[error("the social capture command is not owned by X")]
    WrongProvider,
    /// The command names no tenant, so no owner can be attributed.
    #[error("the social capture command names no tenant")]
    MissingTenant,
}

/// Why a command was not applied.
#[derive(Debug, thiserror::Error)]
enum DeliveryError {
    /// The command is not a valid X capture, and a redelivery can never change that.
    #[error(transparent)]
    Command(#[from] CaptureCommandError),
    /// The capture could not be stored or answered. The broker delivers the command again.
    #[error(transparent)]
    Capture(#[from] PublicCaptureError),
}
