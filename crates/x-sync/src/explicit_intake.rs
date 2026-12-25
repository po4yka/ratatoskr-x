//! The intake of one explicit capture: what the archive answers at once, without a request to X.

use chrono::{DateTime, Utc};
use ratatoskr_identifiers::{CommandId, OperationId, SocialSourceId, UserId};
use ratatoskr_social_contracts::{SourceUnavailability, queued_report, unavailable_report};
use sqlx::types::Uuid;
use sqlx::{Postgres, Transaction};

use crate::explicit_sources::{
    Capture, answer_from_archive, lock_owner_post, queue_operation_report, queue_report,
    removed_since, save_browser_text,
};
use crate::public_capture::PublicCaptureError;

/// How the user sent a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMethod {
    /// The browser extension, which can send the text that the page showed.
    BrowserExtension,
    /// A link through the bot, the web client or a phone.
    SentLink,
}

impl CaptureMethod {
    const fn as_str(self) -> &'static str {
        match self {
            Self::BrowserExtension => "browser_extension",
            Self::SentLink => "sent_link",
        }
    }
}

/// One validated capture command. Its debug output holds no text and no address.
#[derive(Clone)]
pub struct CaptureRequest {
    /// The command, which is captured once.
    pub command_id: CommandId,
    /// The operation that waits for the capture.
    pub operation_id: OperationId,
    /// The user who captured the post.
    pub owner: UserId,
    /// The status id in the permalink, or [`None`] for a permalink that names no post.
    pub provider_post_id: Option<String>,
    /// The handle in the permalink.
    pub author_handle: Option<String>,
    /// The permalink as it came.
    pub original_permalink: String,
    /// How the user sent it.
    pub method: CaptureMethod,
    /// When the user captured the post, by the clock of the device or of Platform.
    pub captured_at: DateTime<Utc>,
    /// When Platform issued the command.
    pub issued_at: DateTime<Utc>,
    /// The text that the browser showed. A text of another method is ignored.
    pub text: Option<String>,
}

impl std::fmt::Debug for CaptureRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CaptureRequest")
            .field("command_id", &self.command_id)
            .field("operation_id", &self.operation_id)
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

impl CaptureRequest {
    /// The text to keep: only the browser extension reads one, and white space is none.
    fn browser_text(&self) -> Option<&str> {
        self.text.as_deref().filter(|text| {
            self.method == CaptureMethod::BrowserExtension && !text.trim().is_empty()
        })
    }
}

/// Stores one capture and answers its operation, on the transaction of the caller.
///
/// - A permalink without a status id, or a command from before X said that the post is deleted:
///   `failed`.
/// - A text for this owner is known, from this command or from before: `queued`, the fact with the
///   operation, and `running`. Knowledge ends the operation.
/// - Otherwise `queued`, and [`crate::PublicCaptureWorker`] ends the operation.
///
/// Returns `false` when this command has a capture already.
///
/// # Errors
/// [`PublicCaptureError`] when a statement, a snapshot or an envelope fails. The caller must then
/// roll back.
pub async fn accept_capture(
    transaction: &mut Transaction<'_, Postgres>,
    request: &CaptureRequest,
    now: DateTime<Utc>,
) -> Result<bool, PublicCaptureError> {
    let owner = request.owner.0;
    let post = match &request.provider_post_id {
        Some(post) => {
            lock_owner_post(transaction, owner, post).await?;
            let removed = removed_since(transaction, owner, post, request.issued_at).await?;
            (!removed).then_some(post)
        }
        None => None,
    };
    let capture = Capture {
        id: Uuid::now_v7(),
        command_id: request.command_id,
        operation_id: request.operation_id,
        owner,
        provider_post_id: request.provider_post_id.clone().unwrap_or_default(),
        author_handle: request.author_handle.clone(),
        acquisition: request.method.as_str().to_owned(),
        captured_at: request.captured_at,
        issued_at: request.issued_at,
    };
    let stored = sqlx::query(
        "insert into x_archive.explicit_captures \
         (capture_id, command_id, operation_id, owner, provider_post_id, author_handle, \
          original_permalink, captured_at, issued_at, acquisition, saved_authority, status, \
          next_attempt_at, reported_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'explicit_user_capture', \
                 case when $12 then 'accepted' else 'unavailable' end, $11, \
                 case when $12 then null else $11 end) \
         on conflict (command_id) do nothing",
    )
    .bind(capture.id)
    .bind(capture.command_id.to_string())
    .bind(capture.operation_id.0)
    .bind(owner)
    .bind(request.provider_post_id.as_deref())
    .bind(capture.author_handle.as_deref())
    .bind(&request.original_permalink)
    .bind(capture.captured_at)
    .bind(capture.issued_at)
    .bind(&capture.acquisition)
    .bind(now)
    .bind(post.is_some())
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    if stored.rows_affected() == 0 {
        return Ok(false);
    }
    if post.is_none() {
        let report = unavailable_report(capture.operation_id, SourceUnavailability::Inaccessible)?;
        queue_report(transaction, &capture, &report).await?;
        return Ok(true);
    }
    queue_report(transaction, &capture, &queued_report(capture.operation_id)?).await?;
    if let Some(text) = request.browser_text() {
        save_browser_text(transaction, &capture, text).await?;
    }
    if let Some(source_id) = answer_from_archive(transaction, &capture, now).await? {
        finish(transaction, &capture, Some(source_id), 0, now).await?;
    }
    Ok(true)
}

/// Ends the operation of a command that this lane cannot map, without storing a capture.
///
/// # Errors
/// [`PublicCaptureError`] when the report cannot be built or queued.
pub async fn refuse_capture(
    transaction: &mut Transaction<'_, Postgres>,
    command_id: CommandId,
    operation_id: OperationId,
    owner: UserId,
) -> Result<(), PublicCaptureError> {
    let report = unavailable_report(operation_id, SourceUnavailability::Inaccessible)?;
    queue_operation_report(
        transaction,
        owner.0,
        Uuid::now_v7(),
        command_id,
        operation_id,
        &report,
    )
    .await
}

/// Marks a queued capture as finished, with its source when it has one. Returns `false` when
/// another worker has finished it already; nothing of the caller may commit then.
pub(crate) async fn finish(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
    source_id: Option<SocialSourceId>,
    attempts: i32,
    now: DateTime<Utc>,
) -> Result<bool, PublicCaptureError> {
    let finished = sqlx::query(
        "update x_archive.explicit_captures \
            set status = case when $2::uuid is null then 'unavailable' else 'resolved' end, \
                attempts = attempts + $3, social_source_id = $2, reported_at = $4, \
                next_attempt_at = $4 \
          where capture_id = $1 and status = 'accepted' and reported_at is null",
    )
    .bind(capture.id)
    .bind(source_id.map(|id| id.0))
    .bind(attempts)
    .bind(now)
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    Ok(finished.rows_affected() == 1)
}
