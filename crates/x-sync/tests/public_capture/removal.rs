//! A provider deletion found by a later capture removes the owner's source (XR-021 CONTRACTS.md
//! R2-09).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use ratatoskr_operation_contracts::OperationStatus;
use ratatoskr_social_contracts::{SocialSourceCaptured, SocialSourceRemoved};
use uuid::Uuid;
use x_persistence::test_support::TestDatabase;
use x_sync::{PublicAnswer, PublicPostFailure};

use crate::support::*;

async fn source_ids(test: &TestDatabase, owner: Uuid) -> Vec<Uuid> {
    sqlx::query_scalar("select social_source_id from x_archive.explicit_sources where owner = $1")
        .bind(owner)
        .fetch_all(test.database.pool())
        .await
        .expect("the sources are readable")
}

/// A known text is not asked for again, so X can deny a published source only when the text of the
/// browser came while X answered.
#[tokio::test]
async fn a_deleted_post_removes_the_source_of_its_owner_and_queues_the_removal() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let (owner, other) = (uuid(9, 1), uuid(9, 2));
    capture_text(&test.database, 1, other, "Kept text.").await;
    let untouched_id = *source_ids(&test, other)
        .await
        .first()
        .expect("the other tenant preserved a source");

    let deleted = seed_capture(&test, 3, owner).await;
    let resolver = Arc::new(LateAnswer {
        database: test.database.clone(),
        owner,
        browser_text: "Kept text.",
        answer: PublicAnswer::free(PublicPostFailure::Deleted),
    });
    let summary = worker(&test, &resolver, &TestClock::at(START))
        .run_due_once()
        .await
        .expect("the pass completes");
    assert_eq!((summary.claimed, summary.unavailable), (1, 1));

    assert!(
        source_ids(&test, owner).await.is_empty(),
        "the owner source is gone"
    );
    assert_eq!(source_ids(&test, other).await, vec![untouched_id]);
    let removed_id = published_source(&test, owner).await;
    let removals = envelopes(&test, "social.source.removed.v1").await;
    let [removal] = removals.as_slice() else {
        panic!("exactly one removal, got {}", removals.len());
    };
    assert_eq!(removal.producer.as_str(), "ratatoskr-x");
    assert_eq!(
        removal.aggregate_id.to_wire(),
        format!("social_source:{removed_id}")
    );
    assert_eq!(
        removal.tenant_id.map(|tenant| tenant.to_string()),
        Some(format!("user:{owner}"))
    );
    let event: SocialSourceRemoved = removal.payload_as().expect("a removal payload");
    let payload = serde_json::to_value(event).expect("the removal serializes");
    assert_eq!(field(&payload, "social_source_id"), removed_id.to_string());
    assert_eq!(field(&payload, "owner"), format!("user:{owner}"));
    assert_eq!(field(&payload, "reason"), "retention_policy");

    let reported: Vec<_> = reports(&test)
        .await
        .into_iter()
        .filter(|(_, report)| report.operation_id.0 == deleted.operation_id)
        .collect();
    let [(_, report)] = reported.as_slice() else {
        panic!("exactly one report for the deleted capture");
    };
    assert_eq!(report.status, OperationStatus::Failed);
    assert_eq!(
        report.error.clone().expect("an error").code.as_str(),
        "social.source.deleted"
    );
    test.cleanup().await.expect("cleanup drops the database");
}

/// The source of the one captured fact of `owner`.
async fn published_source(test: &TestDatabase, owner: Uuid) -> Uuid {
    let tenant = format!("user:{owner}");
    envelopes(test, "social.source.captured.v1")
        .await
        .iter()
        .filter(|fact| fact.tenant_id.map(|id| id.to_string()).as_ref() == Some(&tenant))
        .map(|fact| fact.payload_as::<SocialSourceCaptured>().expect("a fact"))
        .map(|fact| fact.source.social_source_id.0)
        .next()
        .expect("the owner has a captured fact")
}

#[tokio::test]
async fn a_first_capture_of_a_deleted_post_removes_nothing() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    let other = uuid(9, 2);
    capture_text(&test.database, 1, other, "Someone else's source.").await;
    let queued_before = envelopes(&test, "social.source.removed.v1").await.len();

    let capture = seed_capture(&test, 2, owner).await;
    let resolver = ScriptedResolver::new([Err(PublicPostFailure::Deleted)]);
    worker(&test, &resolver, &TestClock::at(START))
        .run_due_once()
        .await
        .expect("the pass completes");

    assert_eq!(queued_before, 0);
    assert!(
        envelopes(&test, "social.source.removed.v1")
            .await
            .is_empty(),
        "no removal for an owner who never preserved the post"
    );
    assert_eq!(source_ids(&test, other).await.len(), 1);
    let state = capture_state(&test, capture.capture_id).await;
    assert_eq!((state.0.as_str(), state.3), ("unavailable", true));
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn inaccessible_and_transient_outcomes_remove_nothing() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    seed_capture(&test, 1, owner).await;
    let clock = TestClock::at(START);
    worker_with(&test, None, &clock)
        .run_due_once()
        .await
        .expect("the link is preserved without a reader");
    let kept = source_ids(&test, owner).await;
    assert_eq!(kept.len(), 1);

    // One capture ends inaccessible; another exhausts its transient attempts.
    seed_capture(&test, 2, owner).await;
    worker(
        &test,
        &ScriptedResolver::new([Err(PublicPostFailure::Inaccessible)]),
        &clock,
    )
    .run_due_once()
    .await
    .expect("the inaccessible pass completes");
    seed_capture(&test, 3, owner).await;
    let transient = ScriptedResolver::new((0..5).map(|_| Err(PublicPostFailure::Transient)));
    let worker = worker(&test, &transient, &clock);
    for _ in 0..5 {
        worker.run_due_once().await.expect("a transient pass");
        clock.advance(31 * 60);
    }
    assert_eq!(transient.calls(), 5, "the attempts ran out");

    assert_eq!(source_ids(&test, owner).await, kept, "the source stays");
    assert!(
        envelopes(&test, "social.source.removed.v1")
            .await
            .is_empty(),
        "no removal for inaccessible or transient outcomes"
    );
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn a_link_of_a_deleted_post_goes_without_a_fact_and_a_restored_post_is_a_new_source() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    let clock = TestClock::at(START);
    seed_capture(&test, 1, owner).await;
    worker_with(&test, None, &clock)
        .run_due_once()
        .await
        .expect("the link is preserved without a reader");
    let first = source_ids(&test, owner).await;
    assert_eq!(first.len(), 1);

    seed_capture(&test, 2, owner).await;
    let resolver = ScriptedResolver::new([
        Err(PublicPostFailure::Deleted),
        Ok(post("After the restore.")),
    ]);
    let worker = worker(&test, &resolver, &clock);
    worker.run_due_once().await.expect("the deletion");
    assert_eq!(source_ids(&test, owner).await, [] as [Uuid; 0]);
    assert!(
        envelopes(&test, "social.source.removed.v1")
            .await
            .is_empty(),
        "no consumer ever learned about the link"
    );
    let removed_at: DateTime<Utc> = sqlx::query_scalar(
        "select removed_at from x_archive.explicit_source_removals where owner = $1",
    )
    .bind(owner)
    .fetch_one(test.database.pool())
    .await
    .expect("the time of the deletion stays");
    assert_eq!(removed_at, clock.current());

    let restored_capture = seed_capture(&test, 3, owner).await;
    let issued_at = removed_at + chrono::Duration::minutes(5);
    sqlx::query("update x_archive.explicit_captures set issued_at = $2 where capture_id = $1")
        .bind(restored_capture.capture_id)
        .bind(issued_at)
        .execute(test.database.pool())
        .await
        .expect("the command came after the deletion");
    worker.run_due_once().await.expect("the restored post");
    let restored = source_ids(&test, owner).await;
    assert_eq!(restored.len(), 1);
    assert_ne!(restored, first, "a new source identity");
    assert_eq!(envelopes(&test, "social.source.captured.v1").await.len(), 1);
    let place: DateTime<Utc> = sqlx::query_scalar(
        "select first_issued_at from x_archive.explicit_sources where owner = $1",
    )
    .bind(owner)
    .fetch_one(test.database.pool())
    .await
    .expect("the new source");
    assert_eq!(
        place, issued_at,
        "the captures before the deletion do not count"
    );
    test.cleanup().await.expect("cleanup drops the database");
}
