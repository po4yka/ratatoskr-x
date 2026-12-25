//! The state machine of an unacknowledged removal: published again with the same bytes and id
//! while Knowledge is silent, ended by an acknowledgement (XR-021 CONTRACTS.md R5-11 rule 4), and
//! kept until then. Real `PostgreSQL` and the real relay with a hand-written publisher instead of
//! a broker.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions and fixture helpers in a test binary"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ratatoskr_service_runtime::{PublishError, Publisher, Relay};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use x_persistence::outbox;
use x_persistence::removal_acknowledgement::{
    AckOutcome, ResendPolicy, acknowledge, queue_due_again, unacknowledged_removals,
};
use x_persistence::test_support::TestDatabase;

const REMOVED: &str = "evt.social.source.removed.v1";
const CAPTURED: &str = "evt.social.source.captured.v1";

/// The first wait is 100 s and the longest 1000 s, so nothing is due by itself during a test.
const POLICY: ResendPolicy =
    ResendPolicy::new(Duration::from_secs(100), Duration::from_secs(1_000));

/// The subject, the message id and the bytes of one publication.
type Sent = (String, String, Vec<u8>);

/// Records every publication; `refuse_next` makes the next one fail like a refusing broker.
#[derive(Clone, Default)]
struct FakeBroker {
    sent: Arc<Mutex<Vec<Sent>>>,
    refusals: Arc<Mutex<VecDeque<PublishError>>>,
}

impl FakeBroker {
    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().expect("not poisoned").clone()
    }

    fn refuse_next(&self, error: PublishError) {
        self.refusals.lock().expect("not poisoned").push_back(error);
    }
}

impl Publisher for FakeBroker {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the trait is async and this broker answers at once"
    )]
    async fn publish(
        &self,
        subject: &str,
        message_id: &str,
        payload: Vec<u8>,
    ) -> Result<u64, PublishError> {
        if let Some(error) = self.refusals.lock().expect("not poisoned").pop_front() {
            return Err(error);
        }
        let mut sent = self.sent.lock().expect("not poisoned");
        sent.push((subject.to_owned(), message_id.to_owned(), payload));
        Ok(u64::try_from(sent.len()).expect("a small count"))
    }
}

/// The relay of the service over a fake broker, and its database.
struct Harness {
    test: TestDatabase,
    broker: FakeBroker,
    relay: Relay<FakeBroker>,
}

impl Harness {
    async fn new() -> Self {
        let test = TestDatabase::create().await.expect("a test database");
        let broker = FakeBroker::default();
        let relay = outbox::relay(&test.database, broker.clone()).expect("the relay builds");
        Self {
            test,
            broker,
            relay,
        }
    }

    fn pool(&self) -> &PgPool {
        self.test.database.pool()
    }

    /// One pass of the relay.
    async fn relay(&self) {
        self.relay
            .pass(&CancellationToken::new())
            .await
            .expect("the relay reads the outbox");
    }

    /// Inserts an unpublished row whose envelope carries only what the transitions read.
    async fn insert(&self, subject: &str, tenant: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into x_archive.outbox (message_id, subject, payload) values ($1, $2, \
             jsonb_build_object('event_id', $1, 'tenant_id', $3::text, 'occurred_at', now()))",
        )
        .bind(id)
        .bind(subject)
        .bind(tenant)
        .execute(self.pool())
        .await
        .expect("the outbox row inserts");
        id
    }

    /// Moves the last publication of `id` back by `seconds`.
    async fn age(&self, id: Uuid, seconds: i32) {
        sqlx::query(
            "update x_archive.outbox \
             set published_at = published_at - make_interval(secs => $2) where message_id = $1",
        )
        .bind(id)
        .bind(f64::from(seconds))
        .execute(self.pool())
        .await
        .expect("the publication is moved");
    }

    async fn queue_again(&self) -> u64 {
        queue_due_again(self.pool(), POLICY)
            .await
            .expect("the due removals are queued")
    }

    async fn acknowledge(&self, id: Uuid, tenant: &str, outcome: AckOutcome) -> bool {
        let mut connection = self.pool().acquire().await.expect("a connection");
        acknowledge(&mut connection, id, tenant, outcome)
            .await
            .expect("a miss is not an error")
    }

    async fn finish(self) {
        self.test.cleanup().await.expect("dropping the database");
    }
}

fn tenant() -> String {
    format!("user:{}", Uuid::now_v7())
}

#[tokio::test]
async fn a_due_unacknowledged_removal_is_published_again_with_the_same_id_and_bytes() {
    let harness = Harness::new().await;
    let removal = harness.insert(REMOVED, &tenant()).await;
    let captured = harness.insert(CAPTURED, &tenant()).await;
    harness.relay().await;
    assert_eq!(harness.broker.sent().len(), 2);

    harness.age(removal, 99).await;
    assert_eq!(harness.queue_again().await, 0, "nothing is due yet");
    harness.age(removal, 1).await;
    harness.age(captured, 100_000).await;
    assert_eq!(harness.queue_again().await, 1, "only the removal is due");
    harness.relay().await;

    let sent = harness.broker.sent();
    assert_eq!(sent.len(), 3, "exactly the removal is sent again: {sent:?}");
    assert_eq!(
        sent[2], sent[0],
        "the same subject, Nats-Msg-Id and stored bytes"
    );
    assert_eq!(
        (sent[2].0.as_str(), &sent[2].1),
        (REMOVED, &removal.to_string())
    );
    assert_eq!(harness.queue_again().await, 0, "the wait starts again");
    harness.finish().await;
}

#[tokio::test]
async fn the_wait_doubles_up_to_the_cap_and_the_copies_never_stop() {
    let harness = Harness::new().await;
    let removal = harness.insert(REMOVED, &tenant()).await;
    harness.relay().await;

    let mut copies = 1;
    for wait in [100, 100, 200, 400, 800, 1_000, 1_000] {
        harness.age(removal, wait - 1).await;
        assert_eq!(
            harness.queue_again().await,
            0,
            "copy {copies} waits {wait} s"
        );
        harness.age(removal, 1).await;
        assert_eq!(harness.queue_again().await, 1, "copy {copies} is due");
        harness.relay().await;
        copies += 1;
        assert_eq!(harness.broker.sent().len(), copies);
    }

    sqlx::query("update x_archive.outbox set resend_count = 2000000000")
        .execute(harness.pool())
        .await
        .expect("a removal that waited for years");
    harness.age(removal, 1_000).await;
    assert_eq!(
        harness.queue_again().await,
        1,
        "a large count is no overflow"
    );
    harness.finish().await;
}

#[tokio::test]
async fn an_acknowledgement_ends_the_resend_and_a_second_one_changes_nothing() {
    let harness = Harness::new().await;
    let owner = tenant();
    let applied = harness.insert(REMOVED, &owner).await;
    let refused = harness.insert(REMOVED, &owner).await;
    harness.relay().await;

    assert!(
        harness
            .acknowledge(applied, &owner, AckOutcome::Applied)
            .await
    );
    // The answer to an earlier copy can arrive while the next copy waits for the relay.
    harness.age(refused, 100).await;
    assert_eq!(harness.queue_again().await, 1);
    assert!(
        harness
            .acknowledge(refused, &owner, AckOutcome::Refused)
            .await
    );
    assert!(
        !harness
            .acknowledge(applied, &owner, AckOutcome::Refused)
            .await,
        "a duplicate acknowledgement changes nothing"
    );

    let outcomes: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "select message_id, ack_outcome from x_archive.outbox \
         where acknowledged_at is not null order by position",
    )
    .fetch_all(harness.pool())
    .await
    .expect("reading the rows");
    assert_eq!(
        outcomes,
        [
            (applied, Some("applied".to_owned())),
            (refused, Some("refused".to_owned()))
        ],
        "the first answer stays"
    );
    harness.age(applied, 100_000).await;
    harness.age(refused, 100_000).await;
    assert_eq!(harness.queue_again().await, 0);
    harness.relay().await;
    assert_eq!(harness.broker.sent().len(), 2, "no copy follows the answer");
    harness.finish().await;
}

#[tokio::test]
async fn an_acknowledgement_for_another_tenant_an_unknown_id_or_another_event_changes_nothing() {
    let harness = Harness::new().await;
    let owner = tenant();
    let removal = harness.insert(REMOVED, &owner).await;
    let captured = harness.insert(CAPTURED, &owner).await;
    harness.relay().await;

    for (id, tenant) in [
        (removal, tenant()),
        (Uuid::now_v7(), owner.clone()),
        (captured, owner.clone()),
    ] {
        assert!(
            !harness.acknowledge(id, &tenant, AckOutcome::Applied).await,
            "{id} must not match"
        );
    }
    let acknowledged: i64 = sqlx::query_scalar(
        "select count(*) from x_archive.outbox where acknowledged_at is not null",
    )
    .fetch_one(harness.pool())
    .await
    .expect("counting acknowledged rows");
    assert_eq!(acknowledged, 0);
    assert!(
        harness
            .acknowledge(removal, &owner, AckOutcome::Applied)
            .await,
        "the same removal does match for its own tenant, so the misses above were misses"
    );
    harness.finish().await;
}

#[tokio::test]
async fn a_copy_that_fails_is_retried_by_the_relay_and_not_counted_twice() {
    let harness = Harness::new().await;
    let removal = harness.insert(REMOVED, &tenant()).await;
    harness.relay().await;
    harness.age(removal, 100).await;
    assert_eq!(harness.queue_again().await, 1);
    harness
        .broker
        .refuse_next(PublishError::Unacknowledged("the broker refused".into()));
    harness.relay().await;

    let (published, resend_count, attempts, delayed): (bool, i32, i32, bool) = sqlx::query_as(
        "select published_at is not null, resend_count, attempt_count, next_attempt_at > now() \
         from x_archive.outbox where message_id = $1",
    )
    .bind(removal)
    .fetch_one(harness.pool())
    .await
    .expect("the row after the refusal");
    assert_eq!(
        (published, resend_count, attempts, delayed),
        (false, 1, 1, true)
    );
    assert_eq!(harness.queue_again().await, 0, "the copy is already queued");
    assert_eq!(harness.broker.sent().len(), 1);

    sqlx::query("update x_archive.outbox set next_attempt_at = now()")
        .execute(harness.pool())
        .await
        .expect("the backoff ends");
    harness.relay().await;
    assert_eq!(harness.broker.sent().len(), 2);
    harness.finish().await;
}

#[tokio::test]
async fn the_unacknowledged_count_and_age_follow_the_acknowledgements() {
    let harness = Harness::new().await;
    let pool = harness.pool();
    let owner = tenant();
    let none = unacknowledged_removals(pool).await.expect("an empty read");
    assert_eq!(none.count, 0);
    assert!(none.oldest_age_seconds.abs() < f64::EPSILON);

    let oldest = harness.insert(REMOVED, &owner).await;
    let newer = harness.insert(REMOVED, &owner).await;
    harness.insert(CAPTURED, &owner).await;
    sqlx::query(
        "update x_archive.outbox set payload = jsonb_set(payload, '{occurred_at}', \
         to_jsonb(now() - interval '120 seconds')) where message_id = $1",
    )
    .bind(oldest)
    .execute(pool)
    .await
    .expect("aging the oldest removal");

    let waiting = unacknowledged_removals(pool)
        .await
        .expect("two removals wait");
    assert_eq!(waiting.count, 2, "only removals are counted");
    assert!(waiting.oldest_age_seconds >= 120.0, "{waiting:?}");
    harness
        .acknowledge(oldest, &owner, AckOutcome::Applied)
        .await;
    let waiting = unacknowledged_removals(pool)
        .await
        .expect("one removal waits");
    assert_eq!(waiting.count, 1);
    assert!(
        waiting.oldest_age_seconds < 120.0,
        "the age is of the one still waiting"
    );
    harness
        .acknowledge(newer, &owner, AckOutcome::Refused)
        .await;
    assert_eq!(unacknowledged_removals(pool).await.expect("none").count, 0);
    harness.finish().await;
}

#[tokio::test]
async fn an_old_row_is_deleted_unless_a_removal_still_waits_for_its_answer() {
    let harness = Harness::new().await;
    let owner = tenant();
    let answered = harness.insert(REMOVED, &owner).await;
    let waiting = harness.insert(REMOVED, &owner).await;
    let fact = harness.insert(CAPTURED, &owner).await;
    let recent = harness.insert(CAPTURED, &owner).await;
    harness.relay().await;
    harness
        .acknowledge(answered, &owner, AckOutcome::Applied)
        .await;
    for id in [answered, waiting, fact] {
        harness.age(id, 8 * 86_400).await;
    }
    let unpublished = harness.insert(CAPTURED, &owner).await;

    let week = Duration::from_hours(7 * 24);
    let delete = async |limit| {
        outbox::delete_settled(harness.pool(), week, limit)
            .await
            .expect("the delete runs")
    };
    assert_eq!(delete(1).await, 1, "a pass is bounded");
    assert_eq!(delete(100).await, 1);
    assert_eq!(delete(100).await, 0);
    let kept: Vec<Uuid> =
        sqlx::query_scalar("select message_id from x_archive.outbox order by position")
            .fetch_all(harness.pool())
            .await
            .expect("the outbox reads");
    assert_eq!(kept, [waiting, recent, unpublished]);
    harness.finish().await;
}
