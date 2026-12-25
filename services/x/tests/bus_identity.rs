//! The service reaches its Edge-provisioned durables through its real connection function under
//! the X stanza of the deployed ACL (XR-021 CONTRACTS.md section R3-01). That stanza lets the
//! identity subscribe only to `_INBOX_x.>`, so a connection without the inbox prefix never
//! receives a `JetStream` reply.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::time::Duration;

use async_nats::jetstream;
use ratatoskr_service_runtime::ComponentState;
use ratatoskr_x::bus::{ACKS_DURABLE, ACKS_SUBJECT, REPORTS_DURABLE, REPORTS_SUBJECT};
use support::{Bus, COMMANDS_DURABLE, EVENTS_STREAM, durable_config, wait_for};
use x_persistence::removal_acknowledgement::ResendPolicy;

mod support;

/// A durable of another producer on the same stream: the X stanza must not reach it.
const SIBLING_DURABLE: &str = "ratatoskr_chatgpt_deletion_acks";

#[tokio::test]
async fn the_service_uses_its_durables_and_publishes_under_the_x_stanza() {
    let bus = Bus::start().await;
    let worker = bus.run(ResendPolicy::default());

    wait_for("every task to be ready", async || {
        worker.readiness.is_ready()
    })
    .await;
    let names: Vec<String> = worker
        .readiness
        .components()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        names,
        [
            "outbox_upkeep",
            "outbox",
            COMMANDS_DURABLE,
            REPORTS_DURABLE,
            ACKS_DURABLE
        ]
    );
    let stored = jetstream::new(bus.client.clone())
        .publish(REPORTS_SUBJECT, "{}".into())
        .await
        .expect("the report publishes")
        .await
        .expect("the broker acknowledges the report");
    assert_eq!(stored.stream, EVENTS_STREAM);
    worker.stop().await;
    bus.finish().await;
}

/// The service never creates a durable or changes one: that could widen the filter of a compromised
/// identity.
#[tokio::test]
async fn a_missing_or_different_durable_keeps_the_service_out_of_readiness() {
    let bus = Bus::start().await;
    let events = bus
        .edge
        .get_stream(EVENTS_STREAM)
        .await
        .expect("the events stream");
    events
        .delete_consumer(REPORTS_DURABLE)
        .await
        .expect("the durable is deleted");
    events
        .delete_consumer(ACKS_DURABLE)
        .await
        .expect("the durable is deleted");
    events
        .create_consumer(durable_config(ACKS_DURABLE, "evt.knowledge.>"))
        .await
        .expect("a durable of another shape");
    let worker = bus.run(ResendPolicy::default());

    wait_for("the command consumer to work", async || {
        worker
            .readiness
            .components()
            .iter()
            .any(|(name, state)| name == COMMANDS_DURABLE && *state == ComponentState::Ready)
    })
    .await;
    wait_for("both consumers to be refused", async || {
        let components = worker.readiness.components();
        [REPORTS_DURABLE, ACKS_DURABLE].iter().all(|durable| {
            components.iter().any(|(name, state)| {
                name == durable && *state == ComponentState::Down("restarting")
            })
        })
    })
    .await;
    assert!(!worker.readiness.is_ready());
    worker.stop().await;
    bus.finish().await;
}

/// XR-021 CONTRACTS.md R5-11 rule 3: the X stanza reaches its own acknowledgement durable and no
/// sibling producer's.
#[tokio::test]
async fn the_x_stanza_fetches_from_its_own_acknowledgement_durable_and_from_no_sibling() {
    let bus = Bus::start().await;
    bus.edge
        .get_stream(EVENTS_STREAM)
        .await
        .expect("the events stream")
        .create_consumer(durable_config(SIBLING_DURABLE, ACKS_SUBJECT))
        .await
        .expect("the durable of the sibling exists");
    bus.publish(ACKS_SUBJECT, "{}".to_owned()).await;

    let context = jetstream::new(bus.client.clone());
    let own = context
        .get_consumer_from_stream(ACKS_DURABLE, EVENTS_STREAM)
        .await
        .expect("the own durable is visible");
    let mut batch = own
        .fetch()
        .max_messages(1)
        .expires(Duration::from_secs(5))
        .messages()
        .await
        .expect("the own durable can be fetched from");
    let delivered = futures_util::StreamExt::next(&mut batch)
        .await
        .expect("the acknowledgement is delivered")
        .expect("the delivery is intact");
    delivered.ack().await.expect("the delivery is acknowledged");

    let sibling = tokio::time::timeout(
        Duration::from_secs(5),
        context.get_consumer_from_stream::<jetstream::consumer::pull::Config, _, _>(
            SIBLING_DURABLE,
            EVENTS_STREAM,
        ),
    )
    .await;
    assert!(
        !matches!(sibling, Ok(Ok(_))),
        "a sibling producer's durable is out of reach of the X stanza"
    );
    bus.finish().await;
}
