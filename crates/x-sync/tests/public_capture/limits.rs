//! What a captured link costs: one daily limit for the whole app, charged before the request, and a
//! preserved link when nothing may be read.

use std::sync::Arc;

use ratatoskr_operation_contracts::OperationStatus;
use uuid::Uuid;
use x_budget::spend::{ResourcePrices, Spend};
use x_persistence::test_support::TestDatabase;
use x_sync::{PublicAnswer, PublicPostFailure, PublicReader, PublicReaderError};

use crate::support::*;

/// What one read of a public post costs with [`PRICES`].
const ONE_READ: Spend = Spend {
    posts: 1,
    cost_microusd: 15_000,
};

/// The status, stage and result of the one report of a capture.
async fn end_of(
    test: &TestDatabase,
    capture: &Seeded,
) -> (OperationStatus, String, Option<String>) {
    let reported = reports(test).await;
    let mine: Vec<_> = reported
        .iter()
        .filter(|(_, report)| report.operation_id.0 == capture.operation_id)
        .collect();
    let [(_, report)] = mine.as_slice() else {
        panic!("exactly one report, got {}", mine.len());
    };
    (
        report.status,
        report
            .stage
            .as_ref()
            .map_or_else(String::new, ToString::to_string),
        report.results.first().map(|result| {
            format!(
                "{} {}",
                result.result_kind.as_str(),
                result.target.to_wire()
            )
        }),
    )
}

/// The link is stored without a text, its operation succeeded, and no consumer hears of it.
pub(crate) async fn assert_only_the_link(test: &TestDatabase, capture: &Seeded) -> Uuid {
    let (source_id, stored): (Uuid, Option<String>) = sqlx::query_as(
        "select source.social_source_id, source.text from x_archive.explicit_sources source \
           join x_archive.explicit_captures capture using (social_source_id) \
          where capture.capture_id = $1",
    )
    .bind(capture.capture_id)
    .fetch_one(test.database.pool())
    .await
    .expect("the capture has a source");
    assert_eq!(stored, None);
    assert_eq!(
        end_of(test, capture).await,
        (
            OperationStatus::Succeeded,
            "capture_preserved".to_owned(),
            Some(format!("social.post social_source:{source_id}"))
        )
    );
    assert_eq!(
        count(
            test,
            "select count(*) from x_archive.outbox where subject like 'evt.social.source.%'"
        )
        .await,
        0
    );
    source_id
}

#[tokio::test]
async fn without_a_reader_a_link_is_preserved_and_a_later_text_makes_it_a_fact() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    let capture = seed_capture(&test, 1, owner).await;

    let summary = worker_with(&test, None, &TestClock::at(START))
        .run_due_once()
        .await
        .expect("the pass completes");

    assert_eq!((summary.claimed, summary.links), (1, 1));
    let source_id = assert_only_the_link(&test, &capture).await;
    capture_text(&test.database, 2, owner, "The text came later.").await;
    let facts = envelopes(&test, "social.source.captured.v1").await;
    let [fact] = facts.as_slice() else {
        panic!("the first fact is a captured one");
    };
    assert_eq!(
        fact.aggregate_id.to_wire(),
        format!("social_source:{source_id}")
    );
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn a_used_limit_sends_nothing_and_the_next_day_reads_the_same_link() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = TestClock::at(START);
    let spend = gate(&test, &clock, 1);
    // A bookmark page of the same app has used the day.
    let page = spend.reserve(ONE_READ).await.expect("the day is empty");
    spend
        .settle(page, ONE_READ)
        .await
        .expect("the page settles");
    let resolver = ScriptedResolver::new([Ok(post("Read a day later."))]);
    let reader = PublicReader::new(Arc::<ScriptedResolver>::clone(&resolver), spend, PRICES)
        .expect("the reader builds");
    let worker = worker_with(&test, Some(reader), &clock);

    let capture = seed_capture(&test, 1, uuid(9, 1)).await;
    let summary = worker.run_due_once().await.expect("the pass completes");
    assert_eq!((summary.claimed, summary.links), (1, 1));
    assert_eq!(resolver.calls(), 0);
    let source_id = assert_only_the_link(&test, &capture).await;

    clock.advance(24 * 60 * 60);
    seed_capture(&test, 2, uuid(9, 1)).await;
    let summary = worker.run_due_once().await.expect("the pass completes");
    assert_eq!(summary.handed_over, 1);
    let facts = envelopes(&test, "social.source.captured.v1").await;
    assert_eq!(
        facts.first().expect("a fact").aggregate_id.to_wire(),
        format!("social_source:{source_id}"),
        "the link keeps its identity"
    );
    test.cleanup().await.expect("cleanup drops the database");
}

/// What the day holds after one read with this answer.
async fn charged(answer: PublicAnswer) -> Spend {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = TestClock::at(START);
    seed_capture(&test, 1, uuid(9, 1)).await;
    let resolver = ScriptedResolver::answering([answer]);
    worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the pass completes");
    assert_eq!(resolver.calls(), 1);
    let used = gate(&test, &clock, 1)
        .used_today()
        .await
        .expect("the count is readable");
    test.cleanup().await.expect("cleanup drops the database");
    used
}

#[tokio::test]
async fn a_read_is_charged_before_it_is_sent_and_corrected_by_the_answer() {
    assert_eq!(charged(answer(Ok(post("A text.")))).await, ONE_READ);
    let free = PublicAnswer::free(PublicPostFailure::Deleted);
    assert_eq!(charged(free).await, Spend::default());
    let lost = PublicAnswer::lost(PublicPostFailure::Transient);
    assert_eq!(
        charged(lost).await,
        ONE_READ,
        "X may have billed an answer that nobody read"
    );
}

#[tokio::test]
async fn used_credits_at_x_preserve_the_link() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let capture = seed_capture(&test, 1, uuid(9, 1)).await;
    let resolver = ScriptedResolver::new([Err(PublicPostFailure::CreditsExhausted)]);
    let summary = worker(&test, &resolver, &TestClock::at(START))
        .run_due_once()
        .await
        .expect("the pass completes");
    assert_eq!((summary.claimed, summary.links), (1, 1));
    assert_only_the_link(&test, &capture).await;
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn a_reader_needs_prices_and_a_limit_that_admits_one_read() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = TestClock::at(START);
    let resolver = ScriptedResolver::new([]);
    let build = |posts, prices| {
        PublicReader::new(
            Arc::<ScriptedResolver>::clone(&resolver),
            gate(&test, &clock, posts),
            prices,
        )
    };
    let unpriced = ResourcePrices {
        user_microusd: 0,
        ..PRICES
    };
    assert!(matches!(
        build(10, unpriced),
        Err(PublicReaderError::PriceMissing)
    ));
    assert!(matches!(
        build(0, PRICES),
        Err(PublicReaderError::LimitBelowOneRead {
            posts: 1,
            cost_microusd: 15_000
        })
    ));
    test.cleanup().await.expect("cleanup drops the database");
}
