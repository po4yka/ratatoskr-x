//! One X permalink end to end (XR-021 CONTRACTS.md S10): a Platform-shaped command is consumed,
//! resolved through the app-only API, and the relay leaves the broker holding the queued report,
//! the owner-scoped social fact and the hand-over to Knowledge, in that order, or the honest
//! `unavailable` report and no social fact at all.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::sync::Arc;

use async_nats::jetstream;
use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_operation_contracts::{OperationReported, OperationStatus};
use ratatoskr_social_contracts::SocialSourceCaptured;
use support::{Bus, EVENTS_STREAM, wait_for};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};
use x_budget::gate::SystemClock;
use x_budget::spend::{ResourcePrices, Spend, SpendGate};
use x_persistence::removal_acknowledgement::ResendPolicy;
use x_sync::test_support::TlsFake;
use x_sync::{AppBearerResolver, CapturePolicy, PublicCaptureWorker, PublicReader};

mod support;

const POST: &str = "1900000000000000007";

fn command(owner: uuid::Uuid, command_id: uuid::Uuid, operation: uuid::Uuid) -> String {
    serde_json::json!({
        "command_id": command_id,
        "command_type": "social.capture.requested.v1",
        "issued_at": "2026-08-27T10:00:00Z",
        "producer": "ratatoskr-platform",
        "aggregate_id": format!("operation:{operation}"),
        "correlation_id": format!("operation:{operation}"),
        "tenant_id": format!("user:{owner}"),
        "schema_version": 1,
        "payload": {
            "operation_id": operation,
            "idempotency_key": {"algorithm": "sha256", "hex": "0000000000000000000000000000000000000000000000000000000000000000"},
            "original_permalink": format!("https://x.com/ada/status/{POST}"),
            "captured_at": "2026-08-27T10:00:00Z",
            "provider": "x",
            "acquisition": "browser_extension",
            "saved_authority": "explicit_user_capture"
        }
    })
    .to_string()
}

async fn x_api(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/2/tweets"))
        .and(query_param("ids", POST))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

fn public_post() -> serde_json::Value {
    serde_json::json!({
        "data": [{
            "id": POST,
            "text": "One public post, end to end.",
            "author_id": "42",
            "created_at": "2026-08-16T09:30:00.000Z"
        }],
        "includes": {"users": [{"id": "42", "name": "Ada Example", "username": "ada"}]}
    })
}

fn not_authorized() -> serde_json::Value {
    serde_json::json!({"errors": [{
        "value": POST,
        "detail": "Sorry, you are not authorized to see the Tweet with id.",
        "title": "Authorization Error",
        "resource_type": "tweet",
        "parameter": "ids",
        "resource_id": POST,
        "type": "https://api.twitter.com/2/problems/not-authorized-for-resource"
    }]})
}

/// Runs one command through the bus tasks and the capture worker; returns the outbox rows in
/// their order with the messages that the broker holds for them.
async fn run_scenario(
    api_base_url: &str,
    extra_ca_pem: Option<&[u8]>,
    owner: uuid::Uuid,
) -> Vec<(uuid::Uuid, String, EventEnvelope)> {
    let bus = Bus::start().await;
    let tasks = bus.run(ResendPolicy::default());
    let (command_id, operation) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    bus.publish(
        x_capture::COMMAND_SUBJECT,
        command(owner, command_id, operation),
    )
    .await;
    wait_for("the capture", async || {
        let captures: i64 = sqlx::query_scalar("select count(*) from x_archive.explicit_captures")
            .fetch_one(bus.database().pool())
            .await
            .expect("the capture count is readable");
        captures == 1
    })
    .await;

    let resolver = AppBearerResolver::new(api_base_url, "end-to-end-token", extra_ca_pem)
        .expect("the resolver");
    let limit = Spend {
        posts: 10,
        cost_microusd: 150_000,
    };
    let prices = ResourcePrices {
        post_microusd: 5_000,
        user_microusd: 10_000,
        media_microusd: None,
    };
    let spend = SpendGate::new(bus.database().clone(), limit, Arc::new(SystemClock));
    let reader = PublicReader::new(Arc::new(resolver), spend, prices).expect("the reader");
    let summary = PublicCaptureWorker::new(
        bus.database().clone(),
        Some(reader),
        Arc::new(SystemClock),
        CapturePolicy::new(5, 8),
    )
    .run_due_once()
    .await
    .expect("the worker pass completes");
    assert_eq!(summary.claimed, 1);

    wait_for("the relay to publish every row", async || {
        let waiting: i64 =
            sqlx::query_scalar("select count(*) from x_archive.outbox where published_at is null")
                .fetch_one(bus.database().pool())
                .await
                .expect("the outbox is readable");
        waiting == 0
    })
    .await;
    tasks.stop().await;
    let rows: Vec<(uuid::Uuid, String, i64)> = sqlx::query_as(
        "select message_id, payload->>'event_type', stream_sequence \
           from x_archive.outbox order by position",
    )
    .fetch_all(bus.database().pool())
    .await
    .expect("the outbox is readable");
    let events = bus
        .edge
        .get_stream(EVENTS_STREAM)
        .await
        .expect("the events stream");
    let mut held = Vec::new();
    for (id, event_type, sequence) in rows {
        let envelope = broker_copy(&events, sequence, id).await;
        held.push((id, event_type, envelope));
    }
    bus.finish().await;
    held
}

/// The envelope at `sequence`, which the broker stored under `Nats-Msg-Id: id`.
async fn broker_copy(
    stream: &jetstream::stream::Stream,
    sequence: i64,
    id: uuid::Uuid,
) -> EventEnvelope {
    let stored = stream
        .get_raw_message(u64::try_from(sequence).expect("a stream sequence"))
        .await
        .expect("the broker holds the message");
    assert_eq!(
        stored
            .headers
            .get(async_nats::header::NATS_MESSAGE_ID)
            .map(|value| value.as_str().to_owned()),
        Some(id.to_string())
    );
    EventEnvelope::from_json(&stored.payload).expect("a complete envelope")
}

fn report(envelope: &EventEnvelope) -> OperationReported {
    envelope.payload_as().expect("an operation report")
}

/// One field of a serialized snapshot; a missing field is a test failure.
fn field(snapshot: &serde_json::Value, name: &str) -> serde_json::Value {
    snapshot
        .get(name)
        .cloned()
        .expect("the snapshot field exists")
}

/// The queued report, the social fact with the operation and the `running` report that leaves the
/// end of the operation to Knowledge, in that order.
fn assert_captured_and_reported(held: &[(uuid::Uuid, String, EventEnvelope)], owner: uuid::Uuid) {
    let types: Vec<&str> = held.iter().map(|(_, kind, _)| kind.as_str()).collect();
    assert_eq!(
        types,
        [
            "platform.operation.reported.v1",
            "social.source.captured.v1",
            "platform.operation.reported.v1",
        ],
        "queued report, the social fact, the hand-over"
    );
    for (id, _, envelope) in held {
        assert_eq!(envelope.event_id.0, *id, "the row id is the event id");
        assert_eq!(envelope.producer.as_str(), "ratatoskr-x");
        assert_eq!(
            envelope.tenant_id.map(|tenant| tenant.to_string()),
            Some(format!("user:{owner}"))
        );
    }
    let queued = report(&held.first().expect("the element exists").2);
    assert_eq!(queued.status, OperationStatus::Queued);
    let captured: SocialSourceCaptured = held
        .get(1)
        .expect("the element exists")
        .2
        .payload_as()
        .expect("a captured fact");
    assert_eq!(captured.operation_id, Some(queued.operation_id));
    let snapshot = serde_json::to_value(captured.source).expect("the snapshot serializes");
    let snapshot_field = |name: &str| field(&snapshot, name);
    assert_eq!(snapshot_field("owner"), format!("user:{owner}"));
    assert_eq!(snapshot_field("external_post_id"), POST);
    assert_eq!(snapshot_field("text"), "One public post, end to end.");
    let handed_over = report(&held.get(2).expect("the element exists").2);
    assert_eq!(handed_over.status, OperationStatus::Running);
    assert_eq!(queued.operation_id, handed_over.operation_id);
    assert_eq!(
        handed_over
            .results
            .first()
            .expect("the element exists")
            .target
            .to_wire(),
        format!(
            "social_source:{}",
            snapshot_field("social_source_id").as_str().expect("an id")
        ),
        "the report points at the fact's source"
    );
}

#[tokio::test]
async fn a_public_post_is_queued_published_and_handed_over_through_the_broker() {
    let api = x_api(ResponseTemplate::new(200).set_body_json(public_post())).await;
    let owner = uuid::Uuid::now_v7();

    let held = run_scenario(&api.uri(), None, owner).await;

    assert_captured_and_reported(&held, owner);
}

#[tokio::test]
async fn a_post_the_app_may_not_read_is_reported_unavailable_with_no_social_fact() {
    let api = x_api(ResponseTemplate::new(200).set_body_json(not_authorized())).await;
    let owner = uuid::Uuid::now_v7();

    let held = run_scenario(&api.uri(), None, owner).await;

    let types: Vec<&str> = held.iter().map(|(_, kind, _)| kind.as_str()).collect();
    assert_eq!(
        types,
        [
            "platform.operation.reported.v1",
            "platform.operation.reported.v1"
        ],
        "the queued report and the terminal report, and no social fact"
    );
    assert_eq!(
        report(&held.first().expect("the element exists").2).status,
        OperationStatus::Queued
    );
    let terminal = report(&held.get(1).expect("the element exists").2);
    assert_eq!(terminal.status, OperationStatus::Failed);
    let error = terminal.error.expect("a failed report carries its error");
    assert_eq!(error.code.as_str(), "social.source.unavailable");
    assert!(!error.retryable);
}

#[tokio::test]
async fn the_success_leg_runs_over_https_with_a_private_ca() {
    let fake = TlsFake::start(public_post().to_string())
        .await
        .expect("the loopback HTTPS fake starts");
    let owner = uuid::Uuid::now_v7();

    let held = run_scenario(&fake.base_url(), Some(fake.ca_pem().as_bytes()), owner).await;

    assert_captured_and_reported(&held, owner);
    assert_eq!(fake.requests(), 1, "the lookup went over TLS to the fake");
    assert_eq!(
        fake.failed_handshakes(),
        0,
        "the fake's certificate was trusted"
    );
}
