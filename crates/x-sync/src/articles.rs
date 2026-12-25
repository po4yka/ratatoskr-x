//! Linked external-article capture and Extractor outcome projection.

use std::collections::HashSet;

use chrono::Utc;
use ratatoskr_document_contracts::{CaptureUrl, ContentCaptureRequested};
use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_identifiers::{ContentDigest, DigestAlgorithm, DigestHex, Extensions, OperationId};
use ratatoskr_operation_contracts::{OperationReported, OperationStatus};
use ratatoskr_service_runtime::{BoxError, Handler, Incoming, Outcome};
use sha2::{Digest as _, Sha256};
use sqlx::PgTransaction;
use sqlx::types::Uuid;
use x_persistence::database::Database;

use crate::envelopes::{EnvelopeFacts, QueueError, entity, queue_command};
use crate::social_sources::lower_hex;

/// The producer of the operation reports about article captures.
const EXTRACTOR: &str = "ratatoskr-extractor";

/// A selected external URL together with its conservative canonical form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedArticleUrl {
    /// Original expanded URL retained as evidence.
    pub original_url: String,
    /// Canonical URL used as the account-scoped deduplication key.
    pub normalized_url: String,
}

/// Persists account-scoped article-capture requests.
#[derive(Debug, Clone)]
pub struct ArticleCaptureService {
    database: Database,
}

impl ArticleCaptureService {
    /// Builds the service over X's owned persistence boundary.
    #[must_use]
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    /// Associates already-expanded external links with one social source.
    ///
    /// # Errors
    /// Returns a persistence error when the association cannot be stored.
    pub async fn capture_expanded_links(
        &self,
        account_id: Uuid,
        social_source_id: Uuid,
        urls: &[String],
    ) -> Result<(), ArticleCaptureError> {
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(ArticleCaptureError::Query)?;
        capture_expanded_links_in_transaction(&mut transaction, account_id, social_source_id, urls)
            .await?;
        transaction
            .commit()
            .await
            .map_err(ArticleCaptureError::Query)?;
        Ok(())
    }
}

/// Persists external capture requests within the caller's source transaction.
pub(crate) async fn capture_expanded_links_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    social_source_id: Uuid,
    urls: &[String],
) -> Result<(), ArticleCaptureError> {
    let selected = select_external_expanded_urls(urls);
    if selected.is_empty() {
        return Ok(());
    }

    let owner_id: Uuid = sqlx::query_scalar(
        "select account.internal_user_id from x_archive.social_sources source \
             join x_archive.accounts account on account.id = source.account_id \
             where source.social_source_id = $1 and source.account_id = $2",
    )
    .bind(social_source_id)
    .bind(account_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(ArticleCaptureError::Query)?;

    for selected_url in selected {
        // A URL the capture contract cannot carry (longer than 2048 characters) can never be
        // extracted, so it never becomes a capture row either.
        let Ok(url) = CaptureUrl::parse(&selected_url.normalized_url) else {
            continue;
        };
        let capture_id = Uuid::now_v7();
        let correlation_id = format!("article_capture:{capture_id}");
        let capture: (Uuid, bool) = sqlx::query_as(
            "with inserted as ( \
                   insert into x_archive.article_captures \
                     (id, account_id, normalized_url, original_url, correlation_id) \
                   values ($1, $2, $3, $4, $5) \
                   on conflict (account_id, normalized_url) do nothing \
                   returning id, true as created \
                 ) \
                 select id, created from inserted \
                 union all \
                 select id, false as created \
                   from x_archive.article_captures \
                  where account_id = $2 and normalized_url = $3 \
                 limit 1",
        )
        .bind(capture_id)
        .bind(account_id)
        .bind(&selected_url.normalized_url)
        .bind(&selected_url.original_url)
        .bind(correlation_id)
        .fetch_one(&mut **transaction)
        .await
        .map_err(ArticleCaptureError::Query)?;
        let (capture_id, created) = capture;

        sqlx::query(
            "insert into x_archive.post_article_links (social_source_id, article_capture_id) \
                 values ($1, $2) on conflict do nothing",
        )
        .bind(social_source_id)
        .bind(capture_id)
        .execute(&mut **transaction)
        .await
        .map_err(ArticleCaptureError::Query)?;

        if created {
            queue_article_command(transaction, owner_id, social_source_id, capture_id, url).await?;
        }
    }

    Ok(())
}

/// Queues the complete `content.capture.requested.v1` command envelope of one new article capture.
async fn queue_article_command(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: Uuid,
    social_source_id: Uuid,
    capture_id: Uuid,
    url: CaptureUrl,
) -> Result<(), QueueError> {
    let digest = Sha256::digest(capture_id.to_string().as_bytes());
    let payload = ContentCaptureRequested {
        operation_id: OperationId(capture_id),
        idempotency_key: ContentDigest {
            algorithm: DigestAlgorithm::Sha256,
            hex: DigestHex::parse(&lower_hex(&digest))?,
        },
        url: Some(url),
        blob: None,
        extensions: Extensions::new(),
    };
    let facts = EnvelopeFacts {
        aggregate: entity("operation", capture_id)?,
        correlation: entity("article_capture", capture_id)?,
        causation: Some(entity("social_source", social_source_id)?),
        owner,
        occurred_at: Utc::now(),
    };
    queue_command(transaction, facts, &payload).await?;
    Ok(())
}

/// Ends the linked-article captures from the operation reports of the Extractor.
///
/// Every producer reports on the same subject, so a report that is not about a capture of this
/// service is skipped. A report of the Extractor that breaks its contract is rejected.
#[derive(Debug, Clone, Copy)]
pub struct ExtractorReportHandler;

impl Handler for ExtractorReportHandler {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Ok(envelope) = EventEnvelope::from_json(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        if envelope.producer.as_str() != EXTRACTOR {
            return Ok(Outcome::Skipped);
        }
        let Ok(report) = envelope.payload_as::<OperationReported>() else {
            return Ok(Outcome::Rejected);
        };
        let ended = match report.status {
            OperationStatus::Succeeded | OperationStatus::PartiallySucceeded => {
                let Some(document) = Document::of(&report) else {
                    return Ok(Outcome::Rejected);
                };
                Some(document)
            }
            OperationStatus::Failed | OperationStatus::Cancelled => None,
            _ => return Ok(Outcome::Skipped),
        };
        Ok(
            if end_capture(transaction, &envelope, &report, ended).await? {
                Outcome::Applied
            } else {
                Outcome::Skipped
            },
        )
    }
}

/// The document that a report names.
struct Document {
    id: Uuid,
    ir_blob: serde_json::Value,
}

impl Document {
    /// The `content.document` result with a Document IR blob that the Extractor owns.
    fn of(report: &OperationReported) -> Option<Self> {
        let result = report
            .results
            .iter()
            .find(|result| result.result_kind.as_str() == "content.document")
            .filter(|result| result.target.kind().as_str() == "document")?;
        let blob = result
            .blob
            .as_ref()
            .filter(|blob| blob.owner_service.as_str() == EXTRACTOR)?;
        Some(Self {
            id: result.target.as_uuid()?,
            ir_blob: serde_json::to_value(blob).ok()?,
        })
    }
}

/// Ends the capture that `report` is about: `completed` with a document, `failed` without one.
/// Returns whether a waiting capture of that operation, correlation and tenant existed.
async fn end_capture(
    transaction: &mut PgTransaction<'_>,
    envelope: &EventEnvelope,
    report: &OperationReported,
    document: Option<Document>,
) -> Result<bool, sqlx::Error> {
    let Some(tenant) = envelope.tenant_id else {
        return Ok(false);
    };
    let (id, blob) = document.map_or((None, None), |document| {
        (Some(document.id.to_string()), Some(document.ir_blob))
    });
    let ended = sqlx::query(
        "update x_archive.article_captures capture \
            set state = case when $4::text is null then 'failed' else 'completed' end, \
                document_id = $4, document_ir_blob = $5, completed_at = now(), updated_at = now() \
           from x_archive.accounts account \
          where account.id = capture.account_id and capture.id = $1 \
            and capture.correlation_id = $2 and account.internal_user_id = $3 \
            and capture.state = 'requested'",
    )
    .bind(report.operation_id.0)
    .bind(envelope.correlation_id.to_wire())
    .bind(tenant.user_id().0)
    .bind(id)
    .bind(blob)
    .execute(&mut **transaction)
    .await?;
    Ok(ended.rows_affected() == 1)
}

/// A linked article could not be requested.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ArticleCaptureError {
    /// A database query failed.
    #[error("the article capture query failed")]
    Query(#[source] sqlx::Error),
    /// The extractor command could not be built or queued.
    #[error(transparent)]
    Queue(#[from] QueueError),
}

/// Selects unique external HTTP(S) links from already expanded provider entities.
#[must_use]
pub fn select_external_expanded_urls(urls: &[String]) -> Vec<SelectedArticleUrl> {
    let mut seen = HashSet::new();
    let mut selected = Vec::new();

    for original_url in urls {
        let Some(normalized_url) = normalize_external_url(original_url) else {
            continue;
        };
        if seen.insert(normalized_url.clone()) {
            selected.push(SelectedArticleUrl {
                original_url: original_url.clone(),
                normalized_url,
            });
        }
    }

    selected
}

fn normalize_external_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..authority_end)?;
    if authority.is_empty() || authority.contains('@') || authority.starts_with('[') {
        return None;
    }
    let (host, port) = split_host_and_port(authority)?;
    if is_x_host(&host) {
        return None;
    }

    let path_and_query = rest.get(authority_end..)?;
    let without_fragment = path_and_query
        .split_once('#')
        .map_or(path_and_query, |(prefix, _)| prefix);
    let (path, query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(path, query)| {
            (path, Some(query))
        });
    let path = if path.is_empty() { "/" } else { path };
    let query = canonical_query(query);

    let default_port =
        (scheme == "http" && port == Some(80)) || (scheme == "https" && port == Some(443));
    let authority = match (port, default_port) {
        (Some(port), false) => format!("{host}:{port}"),
        _ => host,
    };
    let suffix = query.map_or_else(String::new, |query| format!("?{query}"));
    Some(format!("{scheme}://{authority}{path}{suffix}"))
}

fn split_host_and_port(authority: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, raw_port)) if !raw_port.is_empty() => {
            let port = raw_port.parse().ok()?;
            (host, Some(port))
        }
        Some(_) => return None,
        None => (authority, None),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

fn is_x_host(host: &str) -> bool {
    ["x.com", "twitter.com", "t.co"].iter().any(|suffix| {
        host == *suffix
            || host
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn canonical_query(query: Option<&str>) -> Option<String> {
    let mut retained: Vec<&str> = query?
        .split('&')
        .filter(|component| !component.is_empty())
        .filter(|component| {
            let key = component.split_once('=').map_or(*component, |(key, _)| key);
            !is_tracking_key(key)
        })
        .collect();
    retained.sort_unstable();
    (!retained.is_empty()).then(|| retained.join("&"))
}

fn is_tracking_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("utm_") || matches!(key.as_str(), "fbclid" | "gclid")
}
