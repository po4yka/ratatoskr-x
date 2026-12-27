//! What one owner captured of one post, and the facts and reports that follow from it.
//!
//! The intake of a command and the worker that asks X share this module, so a source has one way to
//! change and an operation one way to end. Every row here is keyed by the owner, and nothing here
//! reads what the synchronization of an account stored.

use chrono::{DateTime, Utc};
use ratatoskr_identifiers::{CommandId, EntityRef, EventId, OperationId, SocialSourceId, UserId};
use ratatoskr_operation_contracts::OperationReported;
use ratatoskr_social_contracts::{
    SocialSourceRemoved, SocialSourceSnapshot, handed_over_report, report_envelope,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use sqlx::{Postgres, Transaction};
use x_persistence::outbox::enqueue_event;

use crate::envelopes::{EnvelopeFacts, PRODUCER, QueueError, entity, queue_event, wire_timestamp};
use crate::public_capture::PublicCaptureError;
use crate::public_post::PublicPost;
use crate::social_sources::{
    SourceFact, SourceFacts, SourceProvenance, content_digest, queue_source_event,
};

/// One stored capture of a post.
#[derive(Debug, Clone)]
pub(crate) struct Capture {
    pub(crate) id: Uuid,
    pub(crate) command_id: CommandId,
    pub(crate) operation_id: OperationId,
    pub(crate) owner: Uuid,
    pub(crate) provider_post_id: String,
    pub(crate) author_handle: Option<String>,
    pub(crate) acquisition: String,
    pub(crate) captured_at: DateTime<Utc>,
    pub(crate) issued_at: DateTime<Utc>,
}

impl Capture {
    fn command(&self) -> Result<EntityRef, QueueError> {
        entity("command", self.command_id)
    }
}

/// Serializes every change of one owner's source for one post.
pub(crate) async fn lock_owner_post(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    provider_post_id: &str,
) -> Result<(), PublicCaptureError> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("explicit_source:{owner}:{provider_post_id}"))
        .execute(&mut **transaction)
        .await
        .map_err(PublicCaptureError::Query)?;
    Ok(())
}

/// Whether X said that the post is deleted at or after the time when Platform issued a command.
pub(crate) async fn removed_since(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    provider_post_id: &str,
    issued_at: DateTime<Utc>,
) -> Result<bool, PublicCaptureError> {
    sqlx::query_scalar(
        "select exists (select from x_archive.explicit_source_removals \
          where owner = $1 and provider_post_id = $2 and removed_at >= $3)",
    )
    .bind(owner)
    .bind(provider_post_id)
    .bind(issued_at)
    .fetch_one(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)
}

/// Stores the link of a capture without a text. A source that exists keeps all that it has.
///
/// The place of a new source in a list is the first command for the post, which can be another one
/// that still waits for the worker. A failed one and one from before a deletion do not count.
pub(crate) async fn save_link(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
) -> Result<SocialSourceId, PublicCaptureError> {
    sqlx::query(
        "insert into x_archive.explicit_sources \
           (social_source_id, owner, provider_post_id, acquisition, author_username, captured_at, \
            first_issued_at) \
         values ($1, $2, $3, $4, $5, $6, least($7, ( \
           select min(earlier.issued_at) from x_archive.explicit_captures earlier \
            where earlier.owner = $2 and earlier.provider_post_id = $3 \
              and earlier.status <> 'unavailable' \
              and not exists (select from x_archive.explicit_source_removals removal \
                               where removal.owner = $2 and removal.provider_post_id = $3 \
                                 and removal.removed_at >= earlier.issued_at)))) \
         on conflict (owner, provider_post_id) do nothing",
    )
    .bind(Uuid::now_v7())
    .bind(capture.owner)
    .bind(&capture.provider_post_id)
    .bind(&capture.acquisition)
    .bind(capture.author_handle.as_deref())
    .bind(capture.captured_at)
    .bind(capture.issued_at)
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    sqlx::query_scalar(
        "select social_source_id from x_archive.explicit_sources \
          where owner = $1 and provider_post_id = $2",
    )
    .bind(capture.owner)
    .bind(&capture.provider_post_id)
    .fetch_one(&mut **transaction)
    .await
    .map(SocialSourceId)
    .map_err(PublicCaptureError::Query)
}

/// Stores the text that the browser of the owner showed. A text of the API stays, and so does the
/// text of a command that Platform issued later.
pub(crate) async fn save_browser_text(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
    text: &str,
) -> Result<(), PublicCaptureError> {
    save_link(transaction, capture).await?;
    sqlx::query(
        "update x_archive.explicit_sources \
            set text = $3, text_origin = 'browser_extension', text_issued_at = $4, \
                acquisition = $5, captured_at = $6, \
                author_username = coalesce($7, author_username), updated_at = now() \
          where owner = $1 and provider_post_id = $2 \
            and text_origin is distinct from 'official_api' \
            and (text_issued_at is null or text_issued_at <= $4)",
    )
    .bind(capture.owner)
    .bind(&capture.provider_post_id)
    .bind(text)
    .bind(capture.issued_at)
    .bind(&capture.acquisition)
    .bind(capture.captured_at)
    .bind(capture.author_handle.as_deref())
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    Ok(())
}

/// Stores the post that the paid API returned for this owner. It replaces a text of the browser.
pub(crate) async fn save_post(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
    post: &PublicPost,
) -> Result<(), PublicCaptureError> {
    save_link(transaction, capture).await?;
    sqlx::query(
        "update x_archive.explicit_sources \
            set text = $3, long_text = $4, text_origin = 'official_api', text_issued_at = $5, \
                acquisition = $6, captured_at = $7, author_provider_id = $8, \
                author_username = $9, author_display_name = $10, published_at = $11, \
                expanded_urls = $12::jsonb, updated_at = now() \
          where owner = $1 and provider_post_id = $2",
    )
    .bind(capture.owner)
    .bind(&capture.provider_post_id)
    .bind(&post.text)
    .bind(post.long_text.as_deref())
    .bind(capture.issued_at)
    .bind(&capture.acquisition)
    .bind(capture.captured_at)
    .bind(&post.author.id)
    .bind(post.author.username.as_deref())
    .bind(post.author.name.as_deref())
    .bind(post.published_at)
    .bind(json!(post.expanded_urls).to_string())
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    Ok(())
}

type KnownRow = (
    Uuid,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<DateTime<Utc>>,
    DateTime<Utc>,
    bool,
);

/// The source of an owner whose text is known.
struct KnownSource {
    social_source_id: Uuid,
    acquisition: String,
    author_provider_id: Option<String>,
    author_username: Option<String>,
    author_display_name: Option<String>,
    text: String,
    long_text: Option<String>,
    published_at: Option<DateTime<Utc>>,
    captured_at: DateTime<Utc>,
    was_published: bool,
}

impl From<KnownRow> for KnownSource {
    fn from(row: KnownRow) -> Self {
        let (
            social_source_id,
            acquisition,
            author_provider_id,
            author_username,
            author_display_name,
            text,
            long_text,
            published_at,
            captured_at,
            was_published,
        ) = row;
        Self {
            social_source_id,
            acquisition,
            author_provider_id,
            author_username,
            author_display_name,
            text,
            long_text,
            published_at,
            captured_at,
            was_published,
        }
    }
}

/// The source of an owner for one post, or [`None`] when no text of it is known.
async fn known_source(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    provider_post_id: &str,
) -> Result<Option<KnownSource>, PublicCaptureError> {
    let known: Option<KnownRow> = sqlx::query_as(
        "select social_source_id, acquisition, author_provider_id, author_username, \
                author_display_name, text, long_text, published_at, captured_at, \
                current_content_digest is not null \
           from x_archive.explicit_sources \
          where owner = $1 and provider_post_id = $2 and text is not null",
    )
    .bind(owner)
    .bind(provider_post_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    Ok(known.map(KnownSource::from))
}

/// The contract snapshot of a source whose text is known.
fn known_snapshot(
    owner: Uuid,
    provider_post_id: &str,
    known: &KnownSource,
    digest: &Value,
) -> Result<SocialSourceSnapshot, PublicCaptureError> {
    let permalink = permalink(provider_post_id, known.author_username.as_deref());
    let facts = SourceFacts {
        provider_id: provider_post_id,
        text: &known.text,
        long_text: known.long_text.as_deref(),
        published_at: known.published_at,
        availability: "active",
        author_provider_id: known.author_provider_id.as_deref(),
        author_username: known.author_username.as_deref(),
        author_display_name: known.author_display_name.as_deref(),
        expanded_urls: &[],
        permalink: Some(&permalink),
    };
    Ok(facts.snapshot(
        known.social_source_id,
        owner,
        digest,
        known.captured_at,
        SourceProvenance {
            acquisition: &known.acquisition,
            saved_authority: "explicit_user_capture",
        },
    )?)
}

/// The published snapshot of a captured post as the archive holds it now, or [`None`] when no fact
/// about the post was published or its text is not known.
pub(crate) async fn published_snapshot(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    provider_post_id: &str,
) -> Result<Option<SocialSourceSnapshot>, PublicCaptureError> {
    let known = known_source(transaction, owner, provider_post_id).await?;
    let Some(known) = known.filter(|known| known.was_published) else {
        return Ok(None);
    };
    let digest = text_digest(provider_post_id, &known)?;
    known_snapshot(owner, provider_post_id, &known, &digest).map(Some)
}

/// Answers a capture from the text that the archive knows for this owner: publishes the source with
/// the waiting operation and hands the operation over to Knowledge. Returns [`None`], and changes
/// nothing, when no text is known.
///
/// The fact goes out also when the text did not change: without it nobody would end the operation.
/// The digest is then the same, so Knowledge analyses nothing twice.
pub(crate) async fn answer_from_archive(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
    now: DateTime<Utc>,
) -> Result<Option<SocialSourceId>, PublicCaptureError> {
    let known = known_source(transaction, capture.owner, &capture.provider_post_id).await?;
    let Some(known) = known else {
        return Ok(None);
    };
    let digest = text_digest(&capture.provider_post_id, &known)?;
    let snapshot = known_snapshot(capture.owner, &capture.provider_post_id, &known, &digest)?;
    sqlx::query(
        "update x_archive.explicit_sources set current_content_digest = $2::jsonb \
          where social_source_id = $1",
    )
    .bind(known.social_source_id)
    .bind(digest.to_string())
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    let fact = if known.was_published {
        SourceFact::Updated
    } else {
        SourceFact::Captured
    };
    let waiting = Some((capture.operation_id, capture.command()?));
    queue_source_event(transaction, capture.owner, fact, snapshot, now, waiting).await?;
    let source_id = SocialSourceId(known.social_source_id);
    let report = handed_over_report(capture.operation_id, source_id)?;
    queue_report(transaction, capture, &report).await?;
    Ok(Some(source_id))
}

/// The digest of a captured post covers its text alone. The author, the publication time and the
/// way in which the post came can change with the evidence, and none of them needs a new analysis.
fn text_digest(provider_post_id: &str, known: &KnownSource) -> Result<Value, PublicCaptureError> {
    Ok(content_digest(&json!({
        "provider_id": provider_post_id,
        "text": known.long_text.as_deref().unwrap_or(&known.text),
    }))?)
}

/// The address of a post. X redirects the form without a handle to the right author.
pub(crate) fn permalink(provider_post_id: &str, author_handle: Option<&str>) -> String {
    let author = author_handle.unwrap_or("i");
    format!("https://x.com/{author}/status/{provider_post_id}")
}

/// Records that X said that the post is deleted, deletes the source of the owner and queues the
/// removal fact when a fact about the source was published.
///
/// The closed contract `RemovalReason` has no provider-deleted variant (adding one is a contract
/// change), so the fact carries `retention_policy`. A command that Platform issues later captures
/// the post again as a new source.
pub(crate) async fn remove_deleted(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
    removed_at: DateTime<Utc>,
) -> Result<(), PublicCaptureError> {
    sqlx::query(
        "insert into x_archive.explicit_source_removals (owner, provider_post_id, removed_at) \
         values ($1, $2, $3) on conflict (owner, provider_post_id) do update \
            set removed_at = greatest(explicit_source_removals.removed_at, excluded.removed_at)",
    )
    .bind(capture.owner)
    .bind(&capture.provider_post_id)
    .bind(removed_at)
    .execute(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    let removed: Option<(Uuid, bool)> = sqlx::query_as(
        "delete from x_archive.explicit_sources where owner = $1 and provider_post_id = $2 \
         returning social_source_id, current_content_digest is not null",
    )
    .bind(capture.owner)
    .bind(&capture.provider_post_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PublicCaptureError::Query)?;
    let Some((source_id, true)) = removed else {
        return Ok(());
    };
    let payload: SocialSourceRemoved = serde_json::from_value(json!({
        "social_source_id": source_id,
        "owner": format!("user:{}", capture.owner),
        "reason": "retention_policy",
        "removed_at": wire_timestamp(removed_at),
    }))
    .map_err(|error| QueueError::Payload(error.to_string()))?;
    let aggregate = entity("social_source", source_id)?;
    queue_event(
        transaction,
        EnvelopeFacts {
            correlation: aggregate.clone(),
            aggregate,
            causation: Some(entity("capture", capture.id)?),
            owner: capture.owner,
            occurred_at: removed_at,
        },
        &payload,
    )
    .await?;
    Ok(())
}

/// Queues the complete `platform.operation.reported.v1` envelope of one capture.
pub(crate) async fn queue_report(
    transaction: &mut Transaction<'_, Postgres>,
    capture: &Capture,
    report: &OperationReported,
) -> Result<(), PublicCaptureError> {
    queue_operation_report(
        transaction,
        capture.owner,
        capture.id,
        capture.command_id,
        capture.operation_id,
        report,
    )
    .await
}

/// As [`queue_report`], for an operation whose capture may not be stored.
pub(crate) async fn queue_operation_report(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    capture_id: Uuid,
    command_id: CommandId,
    operation_id: OperationId,
    report: &OperationReported,
) -> Result<(), PublicCaptureError> {
    let envelope = report_envelope(
        PRODUCER,
        UserId(owner),
        operation_id,
        entity("capture", capture_id)?,
        command_id,
        EventId::new_v7(),
        report,
    )?;
    enqueue_event(transaction, &envelope).await?;
    Ok(())
}
