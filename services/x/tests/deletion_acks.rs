//! A removal X published is kept and published again until Knowledge acknowledges it (XR-021
//! CONTRACTS.md R5-11 rule 4): the relay sends the same bytes again under the same `Nats-Msg-Id`,
//! the consumer of the Edge-provisioned durable `ratatoskr_x_deletion_acks` ends the resend, and a
//! message that cannot be attributed to Knowledge is terminated.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_nats::jetstream;
use ratatoskr_x::bus::{ACKS_DURABLE, ACKS_SUBJECT};
use support::{
    Answer, Bus, EVENTS_STREAM, KNOWLEDGE_INBOX_PREFIX, OTHER_OWNER, OWNER, removal_envelope,
    wait_for,
};
use uuid::Uuid;
use x_core::config::LogFormat;
use x_persistence::database::Database;
use x_persistence::removal_acknowledgement::ResendPolicy;

mod support;

async fn insert_removal(database: &Database) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into x_archive.outbox (message_id, subject, payload) \
         values ($1, 'evt.social.source.removed.v1', $2)",
    )
    .bind(id)
    .bind(removal_envelope(id))
    .execute(database.pool())
    .await
    .expect("the removal row seeds");
    id
}

/// The `Nats-Msg-Id` and the bytes of every copy of the removal in the events stream.
async fn copies(bus: &Bus) -> Vec<(String, Vec<u8>)> {
    let mut stream = bus
        .edge
        .get_stream(EVENTS_STREAM)
        .await
        .expect("the events stream");
    let last = stream
        .info()
        .await
        .expect("the stream has info")
        .state
        .last_sequence;
    let mut copies = Vec::new();
    for sequence in 1..=last {
        let raw = stream
            .get_raw_message(sequence)
            .await
            .expect("the stored copy is readable");
        if raw.subject.as_str() == "evt.social.source.removed.v1" {
            let id = raw
                .headers
                .get(async_nats::header::NATS_MESSAGE_ID)
                .expect("the copy carries a Nats-Msg-Id")
                .to_string();
            copies.push((id, raw.payload.to_vec()));
        }
    }
    copies
}

/// Whether the removal is acknowledged, with which outcome, and how often it was sent again.
async fn row_state(database: &Database, id: Uuid) -> (bool, Option<String>, i32) {
    sqlx::query_as(
        "select acknowledged_at is not null, ack_outcome, resend_count \
           from x_archive.outbox where message_id = $1",
    )
    .bind(id)
    .fetch_one(database.pool())
    .await
    .expect("the row is readable")
}

/// Captures the log lines of the process-global subscriber the refusal test installs.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("not poisoned")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("not poisoned")).into_owned()
    }
}

/// The refusal test installs telemetry once for the whole test binary.
static TELEMETRY: OnceLock<(LogBuffer, x_telemetry::TelemetryGuard)> = OnceLock::new();

fn install_telemetry() -> (LogBuffer, x_telemetry::TelemetryGuard) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let guard = x_telemetry::build_with_writer(LogFormat::Json, "info", move || writer.clone())
        .expect("telemetry builds")
        .install()
        .expect("this test binary installs telemetry once");
    (buffer, guard)
}

#[tokio::test]
async fn an_unacknowledged_removal_is_published_again_until_knowledge_acknowledges_it() {
    let bus = Bus::start().await;
    let id = insert_removal(bus.database()).await;
    let policy = ResendPolicy::new(Duration::from_millis(400), Duration::from_secs(2));
    let worker = bus.run(policy);

    wait_for("a second copy in the stream", async || {
        copies(&bus).await.len() >= 2
    })
    .await;
    let sent = copies(&bus).await;
    let first = sent.first().expect("a copy");
    assert_eq!(first.0, id.to_string(), "the message id is the row id");
    assert!(
        sent.iter().all(|copy| copy == first),
        "same Nats-Msg-Id, same bytes"
    );
    let (acknowledged, _, resends) = row_state(bus.database(), id).await;
    assert!(!acknowledged && resends >= 1, "{resends} copies");

    let knowledge =
        async_nats::ConnectOptions::with_nkey(bus.keys.knowledge.seed().expect("a seed"))
            .custom_inbox_prefix(KNOWLEDGE_INBOX_PREFIX)
            .connect(bus.broker.url())
            .await
            .expect("Knowledge connects");
    jetstream::new(knowledge)
        .publish(ACKS_SUBJECT, Answer::applied(id).document().into())
        .await
        .expect("the acknowledgement publishes")
        .await
        .expect("the broker stores the acknowledgement");
    wait_for("the acknowledgement", async || {
        row_state(bus.database(), id).await.0
    })
    .await;
    assert_eq!(
        row_state(bus.database(), id).await.1.as_deref(),
        Some("applied")
    );

    // A copy can be in flight when the answer arrives. After it, none follows.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let settled = copies(&bus).await.len();
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    assert_eq!(copies(&bus).await.len(), settled, "the resend ended");
    worker.stop().await;
    bus.finish().await;
}

#[tokio::test]
async fn a_refused_acknowledgement_stops_the_resend_raises_an_error_and_counts() {
    let (logs, guard) = TELEMETRY.get_or_init(install_telemetry);
    let bus = Bus::start().await;
    let id = insert_removal(bus.database()).await;
    let worker = bus.run(ResendPolicy::default());

    let sequence = bus
        .publish(ACKS_SUBJECT, Answer::refused(id).document())
        .await;
    bus.settled(ACKS_DURABLE, sequence).await;
    worker.stop().await;

    let (acknowledged, outcome, _) = row_state(bus.database(), id).await;
    assert!(acknowledged, "a refusal ends the resend too");
    assert_eq!(outcome.as_deref(), Some("refused"));
    let refusal = logs
        .text()
        .lines()
        .find(|line| line.contains(&id.to_string()) && line.contains("\"ERROR\""))
        .expect("an ERROR line names the refused removal")
        .to_owned();
    assert!(refusal.contains("foreign_subject"), "{refusal}");
    assert!(
        !refusal.contains(OWNER) && !refusal.contains("social_source:"),
        "the line names ids only, never the owner or the subject: {refusal}"
    );
    let metrics = guard.render_metrics();
    assert!(
        metrics
            .lines()
            .any(|line| line.trim() == "x_tombstone_refused_total 1"),
        "the refusal is counted once:\n{metrics}"
    );
    bus.finish().await;
}

#[tokio::test]
async fn acknowledgements_that_name_no_open_removal_are_skipped() {
    let bus = Bus::start().await;
    let id = insert_removal(bus.database()).await;
    let worker = bus.run(ResendPolicy::default());

    let mut last = 0;
    for answer in [
        Answer::applied(Uuid::now_v7()),
        Answer {
            owner: OTHER_OWNER,
            ..Answer::applied(id)
        },
        Answer {
            family: "ai_archive",
            ..Answer::applied(id)
        },
    ] {
        last = bus.publish(ACKS_SUBJECT, answer.document()).await;
    }
    let redelivered = bus.settled(ACKS_DURABLE, last).await;
    assert_eq!(redelivered, 0, "each message was acknowledged once");
    assert_eq!(bus.consumed(ACKS_DURABLE, "skipped").await, 3);
    assert!(!row_state(bus.database(), id).await.0);

    // The right tenant, family and id do end it, and a second answer changes nothing.
    bus.publish(ACKS_SUBJECT, Answer::applied(id).document())
        .await;
    let last = bus
        .publish(ACKS_SUBJECT, Answer::refused(id).document())
        .await;
    bus.settled(ACKS_DURABLE, last).await;
    assert_eq!(bus.consumed(ACKS_DURABLE, "applied").await, 1);
    assert_eq!(
        row_state(bus.database(), id).await.1.as_deref(),
        Some("applied"),
        "the first answer stands"
    );
    worker.stop().await;
    bus.finish().await;
}

#[tokio::test]
async fn messages_that_are_not_a_valid_knowledge_acknowledgement_are_terminated() {
    let bus = Bus::start().await;
    let id = insert_removal(bus.database()).await;
    let worker = bus.run(ResendPolicy::default());

    let changed = |change: fn(&mut serde_json::Value)| {
        let mut document =
            serde_json::from_str(&Answer::applied(id).document()).expect("a document");
        change(&mut document);
        document.to_string()
    };
    let mut last = 0;
    for body in [
        "not json at all".to_owned(),
        Answer {
            producer: "ratatoskr-chatgpt",
            ..Answer::applied(id)
        }
        .document(),
        changed(|document| document["event_type"] = "platform.operation.reported.v1".into()),
        changed(|document| document["payload"]["outcome"] = "refused".into()),
        changed(|document| document["tenant_id"] = OTHER_OWNER.into()),
    ] {
        last = bus.publish(ACKS_SUBJECT, body).await;
    }
    let redelivered = bus.settled(ACKS_DURABLE, last).await;

    assert_eq!(redelivered, 0, "a terminated message is never redelivered");
    assert_eq!(
        bus.consumed(ACKS_DURABLE, "rejected").await,
        4,
        "the message without an id is refused before the inbox"
    );
    assert_eq!(
        row_state(bus.database(), id).await,
        (false, None, 0),
        "nothing that is not Knowledge's changed the removal"
    );
    worker.stop().await;
    bus.finish().await;
}
