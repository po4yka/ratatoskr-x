//! Outcomes of one capture: preserved, recaptured, shared between tenants, or unavailable.

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_operation_contracts::OperationStatus;
use ratatoskr_social_contracts::{SocialSourceCaptured, SocialSourceUpdated};
use std::sync::Arc;
use uuid::Uuid;
use x_persistence::test_support::TestDatabase;
use x_sync::{CaptureRunSummary, PublicAnswer, PublicPost, PublicPostFailure};

use crate::support::*;

#[tokio::test]
async fn a_read_post_is_published_and_its_operation_is_handed_over_once() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    let capture = seed_capture(&test, 1, owner).await;
    let resolver = ScriptedResolver::new([Ok(post("A public post."))]);
    let clock = TestClock::at(START);
    let worker = worker(&test, &resolver, &clock);

    let summary = worker.run_due_once().await.expect("the pass completes");
    assert_eq!((summary.claimed, summary.handed_over), (1, 1));

    let (source_id, stored_owner, stored_text): (Uuid, Uuid, String) =
        sqlx::query_as("select social_source_id, owner, text from x_archive.explicit_sources")
            .fetch_one(test.database.pool())
            .await
            .expect("exactly one owner source exists");
    assert_eq!(stored_owner, owner);
    assert_eq!(stored_text, "A public post.");
    assert_captured_fact(&test, &capture, source_id).await;
    assert_handed_over(&test, &capture, source_id).await;

    let state = capture_state(&test, capture.capture_id).await;
    assert_eq!((state.0.as_str(), state.3), ("resolved", true));
    let linked: Option<Uuid> = sqlx::query_scalar(
        "select social_source_id from x_archive.explicit_captures where capture_id = $1",
    )
    .bind(capture.capture_id)
    .fetch_one(test.database.pool())
    .await
    .expect("the link is readable");
    assert_eq!(linked, Some(source_id));

    let again = worker
        .run_due_once()
        .await
        .expect("the second pass completes");
    assert_eq!(
        again.claimed, 0,
        "a reported capture is never claimed again"
    );
    assert_eq!(resolver.calls(), 1);
    assert_eq!(
        count(&test, "select count(*) from x_archive.outbox").await,
        2
    );
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn a_known_text_is_not_paid_for_again_and_the_new_operation_is_handed_over() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    seed_capture(&test, 1, owner).await;
    let second = seed_capture(&test, 2, owner).await;
    let resolver = ScriptedResolver::new([Ok(post("Version one."))]);
    let clock = TestClock::at(START);

    let summary = worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the pass completes");

    assert_eq!((summary.claimed, summary.handed_over), (2, 2));
    assert_eq!(resolver.calls(), 1, "one text is read once");
    let captured: SocialSourceCaptured = envelopes(&test, "social.source.captured.v1")
        .await
        .first()
        .expect("a captured fact")
        .payload_as()
        .expect("a captured payload");
    let updated = envelopes(&test, "social.source.updated.v1").await;
    let [updated] = updated.as_slice() else {
        panic!("exactly one updated fact, got {}", updated.len());
    };
    let updated: SocialSourceUpdated = updated.payload_as().expect("an updated payload");
    assert_ne!(captured.operation_id, updated.operation_id);
    assert_eq!(captured.source, updated.source, "nothing about it changed");
    let operations: Vec<Uuid> = reports(&test)
        .await
        .iter()
        .map(|(_, report)| {
            assert_eq!(report.status, OperationStatus::Running);
            report.operation_id.0
        })
        .collect();
    assert_eq!(operations.len(), 2);
    assert!(operations.contains(&second.operation_id));
    test.cleanup().await.expect("cleanup drops the database");
}

/// The text of the browser arrives while X answers.
async fn a_browser_text_meets(answer: PublicAnswer) -> (TestDatabase, CaptureRunSummary) {
    let test = TestDatabase::create().await.expect("a disposable database");
    let owner = uuid(9, 1);
    seed_capture(&test, 1, owner).await;
    let resolver = Arc::new(LateAnswer {
        database: test.database.clone(),
        owner,
        browser_text: "What the browser showed.",
        answer,
    });
    let summary = worker(&test, &resolver, &TestClock::at(START))
        .run_due_once()
        .await
        .expect("the pass completes");
    (test, summary)
}

async fn current_text(test: &TestDatabase) -> (String, String) {
    sqlx::query_as("select text, text_origin from x_archive.explicit_sources")
        .fetch_one(test.database.pool())
        .await
        .expect("one source with a text")
}

#[tokio::test]
async fn a_text_of_the_api_wins_over_one_of_the_browser_whichever_comes_first() {
    let expected = ("What X says.".to_owned(), "official_api".to_owned());
    let (test, summary) = a_browser_text_meets(answer(Ok(post("What X says.")))).await;
    assert_eq!(summary.handed_over, 1);
    assert_eq!(current_text(&test).await, expected);

    capture_text(
        &test.database,
        91,
        uuid(9, 1),
        "A later text of the browser.",
    )
    .await;

    assert_eq!(current_text(&test).await, expected);
    let texts: Vec<String> = envelopes(&test, "social.source.updated.v1")
        .await
        .iter()
        .map(|fact| {
            let fact: SocialSourceUpdated = fact.payload_as().expect("an updated payload");
            fact.source.text.expect("a text").to_string()
        })
        .collect();
    assert_eq!(texts, ["What X says.", "What X says."]);
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn two_tenants_capturing_one_public_post_get_distinct_sources_and_their_own_events() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let (alice, bob) = (uuid(9, 1), uuid(9, 2));
    seed_capture(&test, 1, alice).await;
    seed_capture(&test, 2, bob).await;
    let resolver = ScriptedResolver::new([
        Ok(post("Shared public text.")),
        Ok(post("Shared public text.")),
    ]);
    let clock = TestClock::at(START);

    let summary = worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the pass completes");
    assert_eq!(summary.handed_over, 2);

    let sources: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select social_source_id, owner from x_archive.explicit_sources order by owner",
    )
    .fetch_all(test.database.pool())
    .await
    .expect("sources are readable");
    assert_eq!(sources.len(), 2);
    assert_ne!(
        sources.first().expect("the element exists").0,
        sources.get(1).expect("the element exists").0,
        "identities are per owner"
    );
    let captured = envelopes(&test, "social.source.captured.v1").await;
    assert_eq!(captured.len(), 2);
    for (source_id, owner) in &sources {
        let own: Vec<&EventEnvelope> = captured
            .iter()
            .filter(|envelope| {
                envelope.aggregate_id.to_wire() == format!("social_source:{source_id}")
            })
            .collect();
        assert_eq!(own.len(), 1, "each source has its own event");
        assert_eq!(
            own.first()
                .expect("the element exists")
                .tenant_id
                .map(|tenant| tenant.to_string()),
            Some(format!("user:{owner}")),
            "the event is addressed to its owner only"
        );
    }
    let reported = reports(&test).await;
    assert_eq!(reported.len(), 2);
    for (envelope, report) in &reported {
        let source = sources
            .iter()
            .find(|(_, owner)| {
                envelope.tenant_id.map(|tenant| tenant.to_string()) == Some(format!("user:{owner}"))
            })
            .expect("the report names one of the owners");
        assert_eq!(
            report
                .results
                .first()
                .expect("the element exists")
                .target
                .to_wire(),
            format!("social_source:{}", source.0),
            "a report points at the reporting tenant's own source"
        );
    }
    test.cleanup().await.expect("cleanup drops the database");
}

async fn terminal_failure(failure: PublicPostFailure) -> (String, String, bool, i64) {
    let test = TestDatabase::create().await.expect("a disposable database");
    let capture = seed_capture(&test, 1, uuid(9, 1)).await;
    let resolver = ScriptedResolver::new([Err(failure)]);
    let clock = TestClock::at(START);

    let summary = worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the pass completes");
    assert_eq!((summary.claimed, summary.unavailable), (1, 1));

    let reported = reports(&test).await;
    assert_eq!(reported.len(), 1, "exactly one terminal report");
    assert_eq!(
        reported.first().expect("the element exists").1.status,
        OperationStatus::Failed
    );
    assert_eq!(
        reported.first().expect("the element exists").1.results,
        [] as [ratatoskr_operation_contracts::OperationResultRef; 0]
    );
    let error = reported
        .first()
        .expect("the element exists")
        .1
        .error
        .clone()
        .expect("a failed report carries its error");
    let state = capture_state(&test, capture.capture_id).await;
    assert_eq!((state.0.as_str(), state.3), ("unavailable", true));
    let social = count(
        &test,
        "select (select count(*) from x_archive.explicit_sources) \
              + (select count(*) from x_archive.outbox \
                  where subject like 'evt.social.source.%')",
    )
    .await;
    test.cleanup().await.expect("cleanup drops the database");
    (
        error.code.as_str().to_owned(),
        reported
            .first()
            .expect("the element exists")
            .1
            .stage
            .clone()
            .map_or_else(String::new, |stage| stage.to_string()),
        error.retryable,
        social,
    )
}

#[tokio::test]
async fn a_deleted_post_is_reported_deleted_and_publishes_nothing() {
    let (code, stage, retryable, social) = terminal_failure(PublicPostFailure::Deleted).await;
    assert_eq!(code, "social.source.deleted");
    assert_eq!(stage, "capture_unavailable");
    assert!(!retryable);
    assert_eq!(social, 0, "no source and no social event");
}

#[tokio::test]
async fn an_inaccessible_post_is_reported_unavailable_and_publishes_nothing() {
    let (code, _, retryable, social) = terminal_failure(PublicPostFailure::Inaccessible).await;
    assert_eq!(code, "social.source.unavailable");
    assert!(!retryable);
    assert_eq!(social, 0, "no source and no social event");
}

/// A resolved post the shared social contract cannot represent is a permanent failure of that one
/// capture. It must end `Inaccessible` and must never stop the worker, the service or the batch.
async fn assert_unrepresentable_post_ends_unavailable(unrepresentable: PublicPost) {
    let test = TestDatabase::create().await.expect("a disposable database");
    let poison = seed_capture(&test, 1, uuid(9, 1)).await;
    let behind = seed_capture(&test, 2, uuid(9, 2)).await;
    let resolver = ScriptedResolver::new([Ok(unrepresentable), Ok(post("A healthy public post."))]);
    let clock = TestClock::at(START);

    let summary = worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("a post the contract cannot represent does not fail the pass");
    assert_eq!(
        (summary.claimed, summary.unavailable, summary.handed_over),
        (2, 1, 1),
        "the poison capture ends, the next capture in the batch is still served"
    );

    let state = capture_state(&test, poison.capture_id).await;
    assert_eq!((state.0.as_str(), state.3), ("unavailable", true));
    let behind_state = capture_state(&test, behind.capture_id).await;
    assert_eq!(
        (behind_state.0.as_str(), behind_state.3),
        ("resolved", true)
    );

    let reported = reports(&test).await;
    let poison_reports: Vec<_> = reported
        .iter()
        .filter(|(_, report)| report.operation_id.0 == poison.operation_id)
        .collect();
    let [(_, report)] = poison_reports.as_slice() else {
        panic!("exactly one report for the poison capture");
    };
    assert_eq!(report.status, OperationStatus::Failed);
    let error = report
        .error
        .clone()
        .expect("a failed report carries its error");
    assert_eq!(error.code.as_str(), "social.source.unavailable");
    assert!(!error.retryable);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from x_archive.explicit_sources where owner = $1"
        )
        .bind(poison.owner)
        .fetch_one(test.database.pool())
        .await
        .expect("the count is readable"),
        0,
        "no source for the poison capture"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from x_archive.outbox \
              where subject like 'evt.social.source.%' \
                and payload->>'tenant_id' = $1"
        )
        .bind(format!("user:{}", poison.owner))
        .fetch_one(test.database.pool())
        .await
        .expect("the count is readable"),
        0,
        "no social event for the poison capture"
    );
    let again = worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the next pass completes");
    assert_eq!(
        again.claimed, 0,
        "a reported poison capture is never claimed again"
    );
    test.cleanup().await.expect("cleanup drops the database");
}

#[tokio::test]
async fn a_post_with_empty_text_ends_the_capture_unavailable_instead_of_failing_the_pass() {
    assert_unrepresentable_post_ends_unavailable(post("")).await;
}

#[tokio::test]
async fn a_post_with_a_control_character_ends_the_capture_unavailable() {
    assert_unrepresentable_post_ends_unavailable(post("bell \u{7} in the text")).await;
}

#[tokio::test]
async fn a_post_whose_handle_the_contract_rejects_ends_the_capture_unavailable() {
    let mut unrepresentable = post("A public post.");
    unrepresentable.author.username = Some("not a handle!".to_owned());
    assert_unrepresentable_post_ends_unavailable(unrepresentable).await;
}

#[tokio::test]
async fn a_display_name_with_a_control_character_ends_the_capture_unavailable() {
    let mut unrepresentable = post("A public post.");
    unrepresentable.author.name = Some("Ada \u{7}Example".to_owned());
    assert_unrepresentable_post_ends_unavailable(unrepresentable).await;
}

/// The reproduced tenant-isolation leak: a protected post stored by tenant A's sync must never
/// reach tenant B through an explicit capture.
#[tokio::test]
async fn a_protected_post_another_tenant_synced_is_never_published_to_the_capturing_tenant() {
    const PROTECTED_TEXT: &str = "text only A was allowed to see";
    let test = TestDatabase::create().await.expect("a disposable database");
    let author: Uuid = sqlx::query_scalar(
        "insert into x_archive.users (provider_id, parser_version) \
         values ('protected-author', 1) returning id",
    )
    .fetch_one(test.database.pool())
    .await
    .expect("the author seeds");
    sqlx::query(
        "insert into x_archive.posts \
           (provider_id, author_user_id, text, parser_version, availability) \
         values ($1, $2, $3, 1, 'protected')",
    )
    .bind(POST)
    .bind(author)
    .bind(PROTECTED_TEXT)
    .execute(test.database.pool())
    .await
    .expect("the shared row, as tenant A's sync stored it, seeds");
    seed_capture(&test, 1, uuid(9, 2)).await;
    let resolver = ScriptedResolver::new([Err(PublicPostFailure::Inaccessible)]);
    let clock = TestClock::at(START);

    worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the pass completes");

    let reported = reports(&test).await;
    assert_eq!(reported.len(), 1);
    assert_eq!(
        reported.first().expect("the element exists").1.status,
        OperationStatus::Failed
    );
    assert_eq!(
        reported
            .first()
            .expect("the element exists")
            .1
            .error
            .clone()
            .expect("an error")
            .code
            .as_str(),
        "social.source.unavailable"
    );
    assert_eq!(
        count(&test, "select count(*) from x_archive.explicit_sources").await,
        0
    );
    assert_eq!(
        count(
            &test,
            "select count(*) from x_archive.outbox where subject like 'evt.social.source.%'"
        )
        .await,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from x_archive.outbox where payload::text like $1"
        )
        .bind(format!("%{PROTECTED_TEXT}%"))
        .fetch_one(test.database.pool())
        .await
        .expect("the count is readable"),
        0,
        "nothing the other tenant was allowed to read leaves the service"
    );
    let untouched: (String, String) =
        sqlx::query_as("select text, availability from x_archive.posts where provider_id = $1")
            .bind(POST)
            .fetch_one(test.database.pool())
            .await
            .expect("the shared row is still there");
    assert_eq!(
        untouched,
        (PROTECTED_TEXT.to_owned(), "protected".to_owned())
    );
    test.cleanup().await.expect("cleanup drops the database");
}

/// What `select ... from x_archive.explicit_captures` reads for a finished capture: the status,
/// whether the retry time is still ahead of the report, and the report time.
async fn finished_capture_clock(test: &TestDatabase, capture: Uuid) -> (String, bool) {
    sqlx::query_as(
        "select status, next_attempt_at <= reported_at \
           from x_archive.explicit_captures where capture_id = $1 and reported_at is not null",
    )
    .bind(capture)
    .fetch_one(test.database.pool())
    .await
    .expect("the finished capture is readable")
}

#[tokio::test]
async fn a_terminal_capture_leaves_no_future_next_attempt_at() {
    for (label, script, passes) in [
        ("deleted", vec![Err(PublicPostFailure::Deleted)], 1),
        (
            "inaccessible",
            vec![Err(PublicPostFailure::Inaccessible)],
            1,
        ),
        (
            "transient-exhausted",
            vec![
                Err(PublicPostFailure::Transient),
                Err(PublicPostFailure::Transient),
                Err(PublicPostFailure::Transient),
                Err(PublicPostFailure::Transient),
                Err(PublicPostFailure::Transient),
            ],
            5,
        ),
        ("preserved", vec![Ok(post("Preserved."))], 1),
    ] {
        let test = TestDatabase::create().await.expect("a disposable database");
        let capture = seed_capture(&test, 1, uuid(9, 1)).await;
        let resolver = ScriptedResolver::new(script);
        let clock = TestClock::at(START);
        let worker = worker(&test, &resolver, &clock);

        for _ in 0..passes {
            let summary = worker.run_due_once().await.expect("the pass completes");
            assert_eq!(summary.claimed, 1, "{label}: the capture is due");
            let state = capture_state(&test, capture.capture_id).await;
            clock.set(state.2);
        }

        let (status, retry_not_after_report) =
            finished_capture_clock(&test, capture.capture_id).await;
        assert_ne!(status, "accepted", "{label}: the capture is finished");
        assert!(
            retry_not_after_report,
            "{label}: a finished capture must not look like a pending retry"
        );
        test.cleanup().await.expect("cleanup drops the database");
    }
}

#[tokio::test]
async fn a_fact_happens_when_x_writes_it_and_not_when_the_browser_captured_the_post() {
    let test = TestDatabase::create().await.expect("a disposable database");
    seed_capture(&test, 1, uuid(9, 1)).await;
    let resolver = ScriptedResolver::new([Ok(post("A late read."))]);
    let clock = TestClock::at(START);
    worker(&test, &resolver, &clock)
        .run_due_once()
        .await
        .expect("the pass completes");

    let facts = envelopes(&test, "social.source.captured.v1").await;
    let [fact] = facts.as_slice() else {
        panic!("exactly one captured fact, got {}", facts.len());
    };
    assert_eq!(fact.occurred_at.to_string(), START);
    let event: SocialSourceCaptured = fact.payload_as().expect("a captured payload");
    assert_eq!(event.source.captured_at.to_string(), "2026-08-27T09:30:00Z");
    test.cleanup().await.expect("cleanup drops the database");
}
