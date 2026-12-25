//! Linked-article captures complete from the extractor's operation reports (XR-021 CONTRACTS.md
//! S04 and S10): the command leaves through the relay, the report returns through the
//! Edge-provisioned durable, and reports that are not ours never hold up the shared subject.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use ratatoskr_x::bus::{REPORTS_DURABLE, REPORTS_SUBJECT};
use support::{Bus, COMMANDS_STREAM, wait_for};
use x_persistence::database::Database;
use x_persistence::removal_acknowledgement::ResendPolicy;
use x_sync::ArticleCaptureService;

mod support;

/// An account, a social source and a queued article capture; returns the capture and its owner.
async fn queued_article_capture(bus: &Bus) -> (uuid::Uuid, String, uuid::Uuid) {
    let account = bus
        .test
        .seed_account("extractor-report-owner")
        .await
        .expect("the account seeds");
    let author: uuid::Uuid = sqlx::query_scalar(
        "insert into x_archive.users (provider_id, parser_version) \
         values ('report-author', 1) returning id",
    )
    .fetch_one(bus.database().pool())
    .await
    .expect("the author seeds");
    let post: uuid::Uuid = sqlx::query_scalar(
        "insert into x_archive.posts (provider_id, author_user_id, parser_version) \
         values ('report-post', $1, 1) returning id",
    )
    .bind(author)
    .fetch_one(bus.database().pool())
    .await
    .expect("the post seeds");
    let source: uuid::Uuid = sqlx::query_scalar(
        "insert into x_archive.social_sources (account_id, post_id, current_content_digest, \
         acquisition, saved_authority, captured_at) \
         values ($1, $2, '{}'::jsonb, 'official_api', 'authoritative_platform_state', now()) \
         returning social_source_id",
    )
    .bind(account)
    .bind(post)
    .fetch_one(bus.database().pool())
    .await
    .expect("the source seeds");
    ArticleCaptureService::new(bus.database().clone())
        .capture_expanded_links(account, source, &["https://example.test/report".to_owned()])
        .await
        .expect("the article capture is queued");
    let (capture, correlation, owner): (uuid::Uuid, String, uuid::Uuid) = sqlx::query_as(
        "select capture.id, capture.correlation_id, account.internal_user_id \
         from x_archive.article_captures capture \
         join x_archive.accounts account on account.id = capture.account_id",
    )
    .fetch_one(bus.database().pool())
    .await
    .expect("the capture is readable");
    (capture, correlation, owner)
}

fn extractor_report(
    capture: uuid::Uuid,
    correlation: &str,
    owner: uuid::Uuid,
    operation: uuid::Uuid,
) -> String {
    let document = uuid::Uuid::now_v7();
    serde_json::json!({
        "event_id": uuid::Uuid::now_v7(),
        "event_type": "platform.operation.reported.v1",
        "occurred_at": "2026-08-27T12:00:00Z",
        "producer": "ratatoskr-extractor",
        "aggregate_id": format!("operation:{capture}"),
        "correlation_id": correlation,
        "tenant_id": format!("user:{owner}"),
        "schema_version": 1,
        "payload": {
            "operation_id": operation,
            "status": "succeeded",
            "results": [{
                "result_kind": "content.document",
                "target": format!("document:{document}"),
                "blob": {
                    "owner_service": "ratatoskr-extractor",
                    "digest": {"algorithm": "sha256", "hex": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
                    "media_type": "application/json",
                    "length_bytes": 42
                }
            }]
        }
    })
    .to_string()
}

async fn capture_state(database: &Database) -> String {
    sqlx::query_scalar("select state from x_archive.article_captures")
        .fetch_one(database.pool())
        .await
        .expect("the capture is readable")
}

#[tokio::test]
async fn a_relayed_article_capture_completes_from_the_extractor_report() {
    let bus = Bus::start().await;
    let (capture, correlation, owner) = queued_article_capture(&bus).await;
    let worker = bus.run(ResendPolicy::default());
    let mut commands = bus
        .edge
        .get_stream(COMMANDS_STREAM)
        .await
        .expect("the command stream");
    wait_for("the article command in the stream", async || {
        let info = commands.info().await.expect("the stream has info");
        info.state.messages == 1
    })
    .await;

    // A report of another producer, one for an unknown operation, and garbage come first.
    let foreign = extractor_report(capture, &correlation, owner, capture)
        .replace("ratatoskr-extractor", "ratatoskr-instagram");
    let stranger = uuid::Uuid::now_v7();
    let unknown = extractor_report(
        stranger,
        &format!("article_capture:{stranger}"),
        owner,
        stranger,
    );
    let mut last = 0;
    for body in [
        foreign,
        unknown,
        "not json at all".to_owned(),
        extractor_report(capture, &correlation, owner, capture),
    ] {
        last = bus.publish(REPORTS_SUBJECT, body).await;
    }
    bus.settled(REPORTS_DURABLE, last).await;

    assert_eq!(capture_state(bus.database()).await, "completed");
    assert_eq!(bus.consumed(REPORTS_DURABLE, "applied").await, 1);
    assert_eq!(bus.consumed(REPORTS_DURABLE, "skipped").await, 2);
    worker.stop().await;
    bus.finish().await;
}

#[tokio::test]
async fn a_report_that_the_database_refuses_is_delivered_again() {
    let bus = Bus::start().await;
    let (capture, correlation, owner) = queued_article_capture(&bus).await;
    sqlx::query("alter table x_archive.article_captures rename to article_captures_away")
        .execute(bus.database().pool())
        .await
        .expect("the table leaves");
    let worker = bus.run(ResendPolicy::default());
    let last = bus
        .publish(
            REPORTS_SUBJECT,
            extractor_report(capture, &correlation, owner, capture),
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(bus.consumed(REPORTS_DURABLE, "applied").await, 0);

    sqlx::query("alter table x_archive.article_captures_away rename to article_captures")
        .execute(bus.database().pool())
        .await
        .expect("the table returns");
    bus.settled(REPORTS_DURABLE, last).await;
    assert_eq!(capture_state(bus.database()).await, "completed");
    worker.stop().await;
    bus.finish().await;
}
