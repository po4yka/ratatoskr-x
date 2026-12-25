//! A capture that brings the text of the post, and what a later capture does with a known text.
//! None of them makes a request to X: the handler has no client.

#![allow(clippy::expect_used, clippy::panic, reason = "test assertions")]

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_operation_contracts::{OperationReported, OperationStatus};
use ratatoskr_service_runtime::{Disposition, Incoming, Processor as _};
use ratatoskr_social_contracts::{SocialSourceCaptured, SocialSourceSnapshot, SocialSourceUpdated};
use serde_json::{Value, json};
use uuid::Uuid;
use x_capture::{BrowserCaptureHandler, COMMAND_SUBJECT};
use x_persistence::outbox;
use x_persistence::test_support::TestDatabase;

const POST: &str = "1900000000000000007";
const FIRST: &str = "2026-08-27T10:00:00Z";
const LATER: &str = "2026-08-27T11:00:00Z";

/// One command, as Platform sends it.
struct Command {
    owner: Uuid,
    operation: Uuid,
    issued_at: &'static str,
    acquisition: &'static str,
    permalink: String,
    text: Option<String>,
}

impl Command {
    fn new(owner: Uuid) -> Self {
        Self {
            owner,
            operation: Uuid::now_v7(),
            issued_at: FIRST,
            acquisition: "browser_extension",
            permalink: format!("https://x.com/ada/status/{POST}"),
            text: None,
        }
    }

    fn text(mut self, text: &str) -> Self {
        self.text = Some(text.to_owned());
        self
    }

    fn issued_at(mut self, issued_at: &'static str) -> Self {
        self.issued_at = issued_at;
        self
    }

    fn acquisition(mut self, acquisition: &'static str) -> Self {
        self.acquisition = acquisition;
        self
    }

    fn json(&self) -> Value {
        let text = self
            .text
            .as_ref()
            .map(|text| ("text".to_owned(), json!(text)));
        let mut payload = json!({
            "operation_id": self.operation,
            "idempotency_key": {"algorithm": "sha256", "hex": "0".repeat(64)},
            "original_permalink": self.permalink,
            "captured_at": self.issued_at,
            "provider": "x",
            "acquisition": self.acquisition,
            "saved_authority": "explicit_user_capture"
        });
        payload
            .as_object_mut()
            .expect("the payload is an object")
            .extend(text);
        json!({
            "command_id": Uuid::now_v7(),
            "command_type": "social.capture.requested.v1",
            "issued_at": self.issued_at,
            "producer": "ratatoskr-platform",
            "aggregate_id": format!("operation:{}", self.operation),
            "correlation_id": format!("operation:{}", self.operation),
            "tenant_id": format!("user:{}", self.owner),
            "schema_version": 1,
            "payload": payload
        })
    }
}

async fn send(database: &TestDatabase, command: &Value) -> Disposition {
    outbox::processor(
        &database.database,
        "x_browser_capture",
        BrowserCaptureHandler,
    )
    .expect("the processor builds")
    .process(&Incoming::new(COMMAND_SUBJECT, command.to_string()))
    .await
}

async fn deliver(database: &TestDatabase, command: &Command) -> Disposition {
    send(database, &command.json()).await
}

async fn envelopes(database: &TestDatabase) -> Vec<EventEnvelope> {
    let payloads: Vec<Value> =
        sqlx::query_scalar("select payload from x_archive.outbox order by position")
            .fetch_all(database.database.pool())
            .await
            .expect("the outbox is readable");
    payloads
        .iter()
        .map(|payload| {
            EventEnvelope::from_json(payload.to_string().as_bytes()).expect("a complete envelope")
        })
        .collect()
}

/// The reports of one operation as `(status, stage)`.
async fn reports(database: &TestDatabase, operation: Uuid) -> Vec<(OperationStatus, String)> {
    envelopes(database)
        .await
        .iter()
        .filter(|envelope| envelope.event_type.to_string() == "platform.operation.reported.v1")
        .map(|envelope| {
            envelope
                .payload_as::<OperationReported>()
                .expect("a report")
        })
        .filter(|report| report.operation_id.0 == operation)
        .map(|report| {
            let stage = report.stage.map(|stage| stage.to_string());
            (report.status, stage.unwrap_or_default())
        })
        .collect()
}

/// Each social fact as `(type, operation, snapshot)`.
async fn facts(database: &TestDatabase) -> Vec<(&'static str, Option<Uuid>, SocialSourceSnapshot)> {
    envelopes(database)
        .await
        .iter()
        .filter_map(|envelope| match envelope.event_type.to_string().as_str() {
            "social.source.captured.v1" => {
                let fact: SocialSourceCaptured = envelope.payload_as().expect("a captured fact");
                Some(("captured", fact.operation_id.map(|id| id.0), fact.source))
            }
            "social.source.updated.v1" => {
                let fact: SocialSourceUpdated = envelope.payload_as().expect("an updated fact");
                Some(("updated", fact.operation_id.map(|id| id.0), fact.source))
            }
            _ => None,
        })
        .collect()
}

/// The `(type, operation, text)` of each social fact.
async fn told(database: &TestDatabase) -> Vec<(&'static str, Option<Uuid>, String)> {
    facts(database)
        .await
        .into_iter()
        .map(|(kind, operation, source)| {
            let text = source.text.expect("a published fact has a text");
            (kind, operation, text.to_string())
        })
        .collect()
}

fn handed_over() -> Vec<(OperationStatus, String)> {
    vec![
        (OperationStatus::Queued, "capture_queued".to_owned()),
        (OperationStatus::Running, "analysis".to_owned()),
    ]
}

fn refused() -> Vec<(OperationStatus, String)> {
    vec![(OperationStatus::Failed, "capture_unavailable".to_owned())]
}

#[tokio::test]
async fn a_text_from_the_browser_is_published_and_the_operation_is_handed_over() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let owner = Uuid::now_v7();
    let command = Command::new(owner).text("What the browser showed.\nTwo lines.");

    assert_eq!(deliver(&database, &command).await, Disposition::Done);

    assert_eq!(reports(&database, command.operation).await, handed_over());
    let facts = facts(&database).await;
    let [(kind, operation, source)] = facts.as_slice() else {
        panic!("exactly one fact, got {}", facts.len());
    };
    assert_eq!((*kind, *operation), ("captured", Some(command.operation)));
    let source = serde_json::to_value(source).expect("the snapshot serializes");
    assert_eq!(source["text"], "What the browser showed.\nTwo lines.");
    assert_eq!(source["owner"], format!("user:{owner}"));
    assert_eq!(source["acquisition"], "browser_extension");
    assert_eq!(source["saved_authority"], "explicit_user_capture");
    assert_eq!(source["completeness"], "complete");
    assert_eq!(source["captured_at"], FIRST);
    assert_eq!(
        source["permalink"],
        format!("https://x.com/ada/status/{POST}")
    );
    assert!(
        source.get("author").is_none(),
        "the browser names no provider id of the author"
    );
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from x_archive.explicit_captures where status = 'accepted'",
    )
    .fetch_one(database.database.pool())
    .await
    .expect("the count is readable");
    assert_eq!(waiting, 0, "nothing is left for the paid API");
    database.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn a_repeated_text_is_told_again_for_the_waiting_operation() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let owner = Uuid::now_v7();
    let first = Command::new(owner).text("One text.");
    let second = Command::new(owner).text("One text.").issued_at(LATER);
    deliver(&database, &first).await;
    deliver(&database, &second).await;

    let facts = facts(&database).await;
    let [(_, _, before), (kind, operation, after)] = facts.as_slice() else {
        panic!("exactly two facts, got {}", facts.len());
    };
    assert_eq!((*kind, *operation), ("updated", Some(second.operation)));
    assert_eq!(before.social_source_id, after.social_source_id);
    assert_eq!(before.content_digest, after.content_digest);
    assert_eq!(reports(&database, second.operation).await, handed_over());
    database.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn a_link_of_a_post_whose_text_is_known_keeps_the_text_and_needs_no_request() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let owner = Uuid::now_v7();
    deliver(&database, &Command::new(owner).text("Known text.")).await;
    let link = Command::new(owner)
        .acquisition("sent_link")
        .issued_at(LATER);

    assert_eq!(deliver(&database, &link).await, Disposition::Done);

    assert_eq!(
        told(&database).await.get(1),
        Some(&("updated", Some(link.operation), "Known text.".to_owned()))
    );
    assert_eq!(reports(&database, link.operation).await, handed_over());
    database.cleanup().await.expect("cleanup");
}

/// Platform stamps `issued_at`. The bus can deliver a waiting command after a later one.
#[tokio::test]
async fn an_older_command_does_not_take_back_a_newer_text() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let owner = Uuid::now_v7();
    deliver(
        &database,
        &Command::new(owner).text("The newer text.").issued_at(LATER),
    )
    .await;
    let late = Command::new(owner).text("The older text.");
    deliver(&database, &late).await;

    let told = told(&database).await;
    assert_eq!(
        told.get(1),
        Some(&(
            "updated",
            Some(late.operation),
            "The newer text.".to_owned()
        ))
    );
    database.cleanup().await.expect("cleanup");
}

/// The place of a post in the list of its owner follows Platform, and not the bus or a later text.
#[tokio::test]
async fn the_first_command_keeps_the_place_of_the_post() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let owner = Uuid::now_v7();
    let link = Command::new(owner).acquisition("sent_link");
    deliver(&database, &link).await;
    let text = Command::new(owner).text("A later text.").issued_at(LATER);
    deliver(&database, &text).await;

    let place: String = sqlx::query_scalar(
        "select to_char(first_issued_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
           from x_archive.explicit_sources",
    )
    .fetch_one(database.database.pool())
    .await
    .expect("one source");
    assert_eq!(place, FIRST);
    database.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn the_text_of_one_owner_never_reaches_another() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let (ada, ben) = (Uuid::now_v7(), Uuid::now_v7());
    deliver(&database, &Command::new(ada).text("Only for one owner.")).await;
    let link = Command::new(ben).acquisition("sent_link");
    deliver(&database, &link).await;

    assert_eq!(
        reports(&database, link.operation).await,
        vec![(OperationStatus::Queued, "capture_queued".to_owned())],
        "the post is unknown for the other owner"
    );
    let to_ben = envelopes(&database)
        .await
        .iter()
        .filter(|envelope| {
            envelope.tenant_id.map(|tenant| tenant.to_string()) == Some(format!("user:{ben}"))
        })
        .map(|envelope| serde_json::to_string(envelope).expect("the envelope serializes"))
        .collect::<String>();
    assert!(!to_ben.contains("Only for one owner."));
    database.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn white_space_and_the_text_of_a_sent_link_are_no_text() {
    let database = TestDatabase::create().await.expect("a disposable database");
    for command in [
        Command::new(Uuid::now_v7()).text(" \n\t "),
        Command::new(Uuid::now_v7())
            .text("Not from the browser.")
            .acquisition("sent_link"),
    ] {
        assert_eq!(deliver(&database, &command).await, Disposition::Done);
        assert_eq!(
            reports(&database, command.operation).await,
            vec![(OperationStatus::Queued, "capture_queued".to_owned())]
        );
    }
    assert_eq!(facts(&database).await.len(), 0);
    let stored: String = sqlx::query_scalar(
        "select coalesce(string_agg(capture::text, ''), '') from x_archive.explicit_captures capture",
    )
    .fetch_one(database.database.pool())
    .await
    .expect("the captures are readable");
    assert!(!stored.contains("Not from the browser."));
    database.cleanup().await.expect("cleanup");
}

/// An address without a handle gives no author name, and the handle of an address is not trusted
/// when it does not look like one.
#[tokio::test]
async fn the_permalink_of_a_fact_is_built_from_the_checked_parts_of_the_address() {
    let database = TestDatabase::create().await.expect("a disposable database");
    for (address, expected) in [
        (
            format!("https://x.com/i/web/status/{POST}?s=20"),
            format!("https://x.com/i/status/{POST}"),
        ),
        (
            format!("https://twitter.com/%2e%2e/status/{POST}"),
            format!("https://x.com/i/status/{POST}"),
        ),
        (
            format!("https://mobile.twitter.com/Ada_1/status/{POST}#frag"),
            format!("https://x.com/Ada_1/status/{POST}"),
        ),
    ] {
        let mut command = Command::new(Uuid::now_v7()).text("A text.");
        command.permalink = address;
        deliver(&database, &command).await;
        let facts = facts(&database).await;
        let (_, _, source) = facts.last().expect("a fact");
        assert_eq!(
            source.permalink.as_ref().map(ToString::to_string),
            Some(expected)
        );
    }
    database.cleanup().await.expect("cleanup");
}

/// X said that the post is deleted at 10:30. A command from before must not bring it back.
#[tokio::test]
async fn a_command_from_before_the_deletion_is_refused_and_a_later_one_captures_again() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let owner = Uuid::now_v7();
    sqlx::query(
        "insert into x_archive.explicit_source_removals (owner, provider_post_id, removed_at) \
         values ($1, $2, '2026-08-27T10:30:00Z')",
    )
    .bind(owner)
    .bind(POST)
    .execute(database.database.pool())
    .await
    .expect("the removal seeds");

    for early in [
        Command::new(owner).text("From before."),
        Command::new(owner).acquisition("sent_link"),
    ] {
        assert_eq!(deliver(&database, &early).await, Disposition::Done);
        assert_eq!(reports(&database, early.operation).await, refused());
    }
    assert_eq!(facts(&database).await.len(), 0);

    let later = Command::new(owner).text("From after.").issued_at(LATER);
    deliver(&database, &later).await;
    assert_eq!(
        told(&database).await,
        vec![("captured", Some(later.operation), "From after.".to_owned())]
    );
    database.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn a_capture_with_another_provenance_fails_its_operation_and_stores_nothing() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let command = Command::new(Uuid::now_v7())
        .text("A text.")
        .acquisition("data_export");

    assert_eq!(
        deliver(&database, &command).await,
        Disposition::Reject("rejected_by_handler")
    );
    assert_eq!(reports(&database, command.operation).await, refused());
    let stored: i64 = sqlx::query_scalar(
        "select (select count(*) from x_archive.explicit_captures) \
              + (select count(*) from x_archive.explicit_sources)",
    )
    .fetch_one(database.database.pool())
    .await
    .expect("the count is readable");
    assert_eq!(stored, 0);
    database.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn a_redelivery_adds_nothing_also_after_the_inbox_forgot_the_command() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let command = Command::new(Uuid::now_v7()).text("Once.").json();
    send(&database, &command).await;
    let before = envelopes(&database).await.len();
    assert_eq!(before, 3, "two reports and one fact");
    assert_eq!(send(&database, &command).await, Disposition::Done);
    sqlx::query("delete from x_archive.inbox")
        .execute(database.database.pool())
        .await
        .expect("the inbox forgets");
    assert_eq!(send(&database, &command).await, Disposition::Done);
    assert_eq!(envelopes(&database).await.len(), before);
    database.cleanup().await.expect("cleanup");
}
