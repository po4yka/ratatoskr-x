//! No path may delete a `social.source.removed.v1` outbox row that Knowledge has not acknowledged
//! (XR-021 CONTRACTS.md R5-11 rule 4): the events stream drops its oldest messages, so the row is
//! the only copy of the deletion the service can send again. The
//! guard lives in the schema, where every present and future path meets it.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use sqlx::types::Uuid;
use x_persistence::removal_acknowledgement::{AckOutcome, REMOVAL_SUBJECT, acknowledge};
use x_persistence::test_support::TestDatabase;

const OWNER: &str = "user:018f0000-0000-7000-8000-000000000005";

async fn insert_row(test: &TestDatabase, subject: &str, published: bool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into x_archive.outbox (message_id, subject, payload, published_at) \
         values ($1, $2, $3, case when $4 then now() end)",
    )
    .bind(id)
    .bind(subject)
    .bind(serde_json::json!({"tenant_id": OWNER}))
    .bind(published)
    .execute(test.database.pool())
    .await
    .expect("the outbox row seeds");
    id
}

async fn exists(test: &TestDatabase, id: Uuid) -> bool {
    sqlx::query_scalar("select count(*) = 1 from x_archive.outbox where message_id = $1")
        .bind(id)
        .fetch_one(test.database.pool())
        .await
        .expect("the row count is readable")
}

#[tokio::test]
async fn an_unacknowledged_removal_cannot_be_deleted_published_or_not() {
    let test = TestDatabase::create().await.expect("a disposable database");
    for published in [false, true] {
        let id = insert_row(&test, REMOVAL_SUBJECT, published).await;

        let result = sqlx::query("delete from x_archive.outbox where message_id = $1")
            .bind(id)
            .execute(test.database.pool())
            .await;

        assert!(
            result.is_err(),
            "published={published}: the delete of an unacknowledged removal must fail"
        );
        assert!(
            exists(&test, id).await,
            "published={published}: the row stays"
        );
    }
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn an_acknowledged_removal_and_every_other_event_type_can_be_deleted() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let removal = insert_row(&test, REMOVAL_SUBJECT, true).await;
    let mut connection = test.database.pool().acquire().await.expect("a connection");
    acknowledge(&mut connection, removal, OWNER, AckOutcome::Refused)
        .await
        .expect("the removal is acknowledged");
    drop(connection);
    let mut others = Vec::new();
    for subject in [
        "evt.social.source.captured.v1",
        "evt.social.source.updated.v1",
        "evt.platform.operation.reported.v1",
        "cmd.content.capture.requested.v1",
    ] {
        others.push(insert_row(&test, subject, false).await);
    }

    sqlx::query("delete from x_archive.outbox where message_id = any($1)")
        .bind([vec![removal], others.clone()].concat())
        .execute(test.database.pool())
        .await
        .expect("acknowledged removals and other facts are deletable");

    assert!(!exists(&test, removal).await);
    for id in others {
        assert!(!exists(&test, id).await);
    }
    test.cleanup().await.expect("cleanup drops the database");
}

/// A retention-style sweep that does not exclude the unacknowledged removal is refused as a whole,
/// and the predicate of the rule lets the same sweep through.
#[tokio::test]
async fn a_sweep_must_exclude_unacknowledged_removals() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let waiting = insert_row(&test, REMOVAL_SUBJECT, true).await;
    let captured = insert_row(&test, "evt.social.source.captured.v1", true).await;

    let blind = sqlx::query("delete from x_archive.outbox where published_at is not null")
        .execute(test.database.pool())
        .await;
    assert!(blind.is_err(), "a sweep that ignores the rule is refused");
    assert!(
        exists(&test, captured).await,
        "the refused sweep deleted nothing"
    );

    sqlx::query(
        "delete from x_archive.outbox where published_at is not null \
            and not (subject = 'evt.social.source.removed.v1' and acknowledged_at is null)",
    )
    .execute(test.database.pool())
    .await
    .expect("the sweep with the rule's predicate succeeds");
    assert!(!exists(&test, captured).await);
    assert!(
        exists(&test, waiting).await,
        "the unacknowledged removal survives"
    );
    test.cleanup().await.expect("cleanup drops the database");
}
