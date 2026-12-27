//! `POST /internal/library/restatements`: a post whose content did not change goes to Knowledge
//! again, and the rules that keep a post away from it still hold.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request};
use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_service_runtime::{Disposition, Incoming, Processor as _};
use ratatoskr_social_contracts::{SocialSourceCaptured, SocialSourceUpdated};
use ratatoskr_x::read_api::product_router;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;
use x_budget::gate::{BudgetClass, BudgetGate, Clock, SystemClock};
use x_capture::{BrowserCaptureHandler, COMMAND_SUBJECT};
use x_persistence::outbox;
use x_persistence::test_support::TestDatabase;
use x_sync::{BookmarkPage, BookmarkPageSource, BookmarkSnapshotService, BookmarkSourceError};

const ROUTE: &str = "/internal/library/restatements";
const LOOPBACK: &str = "127.0.0.1:40000";
const POST: &str = "1900000000000000007";

/// One page with one bookmarked post.
#[derive(Debug)]
struct OnePage;

impl BookmarkPageSource for OnePage {
    fn fetch_page<'a>(
        &'a self,
        _continuation: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<BookmarkPage, BookmarkSourceError>> + Send + 'a>> {
        let payload = json!({
            "data": [{
                "id": POST,
                "text": "An invented bookmarked post.",
                "author_id": "987654321",
                "created_at": "2026-08-16T09:30:00.120Z"
            }],
            "includes": {"users": [{
                "id": "987654321",
                "name": "Example User",
                "username": "example_user"
            }]}
        });
        let envelope = serde_json::from_value(payload).expect("the fixture decodes");
        Box::pin(async move { Ok(BookmarkPage::new(envelope, None)) })
    }
}

struct Archive {
    test: TestDatabase,
    router: Router,
}

impl Archive {
    async fn new() -> Self {
        let test = TestDatabase::create().await.expect("a disposable database");
        let router = product_router(test.database.clone(), false);
        Self { test, router }
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.test.database.pool()
    }

    /// Synchronizes one bookmark and returns its owner and its source.
    async fn bookmark(&self) -> (Uuid, Uuid) {
        let account = self
            .test
            .seed_account("restated-owner")
            .await
            .expect("the account seeds");
        self.synchronize(account).await;
        sqlx::query_as(
            "select account.internal_user_id, source.social_source_id \
               from x_archive.accounts account \
               join x_archive.social_sources source on source.account_id = account.id \
              where account.id = $1",
        )
        .bind(account)
        .fetch_one(self.pool())
        .await
        .expect("the source is stored")
    }

    async fn synchronize(&self, account: Uuid) {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let budget = BudgetGate::with_clock(
            self.test.database.clone(),
            BudgetClass::Read,
            10,
            3_600,
            Arc::clone(&clock),
        )
        .expect("the budget configuration is valid");
        BookmarkSnapshotService::new(self.test.database.clone(), budget, clock)
            .run(account, &OnePage, None)
            .await
            .expect("the bookmark snapshot completes");
    }

    /// Captures the post as Platform sends it, and returns the source.
    async fn capture(&self, owner: Uuid, text: Option<&str>) -> Uuid {
        let operation = Uuid::now_v7();
        let mut payload = json!({
            "operation_id": operation,
            "idempotency_key": {"algorithm": "sha256", "hex": "0".repeat(64)},
            "original_permalink": format!("https://x.com/ada/status/{POST}"),
            "captured_at": "2026-08-27T10:00:00Z",
            "provider": "x",
            "acquisition": "browser_extension",
            "saved_authority": "explicit_user_capture"
        });
        if let Some(text) = text {
            payload["text"] = json!(text);
        }
        let command = json!({
            "command_id": Uuid::now_v7(),
            "command_type": "social.capture.requested.v1",
            "issued_at": "2026-08-27T10:00:00Z",
            "producer": "ratatoskr-platform",
            "aggregate_id": format!("operation:{operation}"),
            "correlation_id": format!("operation:{operation}"),
            "tenant_id": format!("user:{owner}"),
            "schema_version": 1,
            "payload": payload
        });
        let done = outbox::processor(
            &self.test.database,
            "x_browser_capture",
            BrowserCaptureHandler,
        )
        .expect("the processor builds")
        .process(&Incoming::new(COMMAND_SUBJECT, command.to_string()))
        .await;
        assert_eq!(done, Disposition::Done);
        sqlx::query_scalar(
            "select social_source_id from x_archive.explicit_sources where owner = $1",
        )
        .bind(owner)
        .fetch_optional(self.pool())
        .await
        .expect("the sources are readable")
        .unwrap_or_default()
    }

    async fn execute(&self, statement: &'static str) {
        sqlx::raw_sql(statement)
            .execute(self.pool())
            .await
            .expect("the statement runs");
    }

    async fn send(&self, method: Method, peer: Option<&str>, body: String) -> (u16, Value) {
        self.request(method, ROUTE, peer, body).await
    }

    async fn request(
        &self,
        method: Method,
        uri: &str,
        peer: Option<&str>,
        body: String,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .expect("the request builds");
        if let Some(peer) = peer {
            let peer: SocketAddr = peer.parse().expect("a literal address");
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("the body arrives");
        (
            status,
            serde_json::from_slice(&body).expect("the body is JSON"),
        )
    }

    async fn restate(&self, owner: Uuid, source_id: Uuid) -> (u16, Value) {
        self.send(
            Method::POST,
            Some(LOOPBACK),
            body(owner, "social", source_id),
        )
        .await
    }

    /// The social facts about `source_id`, oldest first.
    async fn facts(&self, source_id: Uuid) -> Vec<EventEnvelope> {
        let rows: Vec<Value> = sqlx::query_scalar(
            "select payload from x_archive.outbox where payload ->> 'aggregate_id' = $1 \
              order by position",
        )
        .bind(format!("social_source:{source_id}"))
        .fetch_all(self.pool())
        .await
        .expect("the outbox is readable");
        rows.iter()
            .map(|row| {
                EventEnvelope::from_json(row.to_string().as_bytes()).expect("a complete envelope")
            })
            .collect()
    }

    /// The rows of both kinds of sources, which a restatement leaves as they are.
    async fn stored(&self) -> Vec<String> {
        sqlx::query_scalar(
            "select to_jsonb(s)::text from x_archive.social_sources s \
             union all select to_jsonb(r)::text from x_archive.social_source_revisions r \
             union all select to_jsonb(e)::text from x_archive.explicit_sources e order by 1",
        )
        .fetch_all(self.pool())
        .await
        .expect("the sources are readable")
    }

    /// States `source_id` twice and compares each fact with the ordinary one.
    async fn assert_stated_each_time(&self, owner: Uuid, source_id: Uuid) {
        let before = self.stored().await;
        for _ in 0..2 {
            assert_eq!(self.restate(owner, source_id).await, state("stated"));
        }
        let facts = self.facts(source_id).await;
        assert_eq!(facts.len(), 3);
        let ordinary: SocialSourceCaptured = facts[0].payload_as().expect("the ordinary fact");
        for pair in facts.windows(2) {
            assert!(pair[0].event_id < pair[1].event_id, "each event id is new");
            assert!(pair[0].occurred_at < pair[1].occurred_at);
            assert_eq!(pair[0].tenant_id, pair[1].tenant_id);
            let again: SocialSourceUpdated = pair[1].payload_as().expect("the restated fact");
            assert_eq!(again.source, ordinary.source);
            assert_eq!(again.operation_id, None, "no operation waits for it");
            assert_eq!(pair[1].causation_id, None);
        }
        assert_eq!(self.stored().await, before);
    }

    async fn finish(self) {
        self.test
            .cleanup()
            .await
            .expect("the test database is dropped");
    }
}

fn body(owner: Uuid, family: &str, source_id: Uuid) -> String {
    json!({"owner": owner, "family": family, "source_id": source_id}).to_string()
}

fn state(name: &str) -> (u16, Value) {
    (200, json!({"state": name}))
}

fn assert_refused((status, body): &(u16, Value), expected: u16, code: &str) {
    assert_eq!(*status, expected, "{body}");
    assert_eq!(body["code"], code, "{body}");
}

#[tokio::test]
async fn an_unchanged_bookmark_is_stated_again_each_time() {
    let archive = Archive::new().await;
    let (owner, source) = archive.bookmark().await;
    archive.assert_stated_each_time(owner, source).await;

    // The next scan compares with the same content as before.
    let account: Uuid = sqlx::query_scalar("select id from x_archive.accounts")
        .fetch_one(archive.pool())
        .await
        .expect("the account is stored");
    archive.synchronize(account).await;
    assert_eq!(archive.facts(source).await.len(), 3);
    archive.finish().await;
}

#[tokio::test]
async fn a_captured_post_is_stated_again_each_time_without_its_operation() {
    let archive = Archive::new().await;
    let owner = Uuid::now_v7();
    let source = archive
        .capture(owner, Some("What the browser showed."))
        .await;
    archive.assert_stated_each_time(owner, source).await;
    archive.finish().await;
}

#[tokio::test]
async fn unknown_foreign_and_removed_posts_look_the_same() {
    let archive = Archive::new().await;
    let (owner, bookmark) = archive.bookmark().await;
    let capture = archive
        .capture(owner, Some("What the browser showed."))
        .await;
    let unknown = archive.restate(owner, Uuid::now_v7()).await;
    assert_refused(&unknown, 404, "x.library.source_not_found");
    for source in [bookmark, capture] {
        assert_eq!(archive.restate(Uuid::now_v7(), source).await, unknown);
    }

    // What a takedown leaves, and what a deletion at X leaves of a captured post.
    archive
        .execute(
            "update x_archive.social_sources set removed_at = now(), \
               removal_reason = 'retention_policy', snapshot = null; \
             delete from x_archive.explicit_sources",
        )
        .await;
    for source in [bookmark, capture] {
        assert_eq!(archive.restate(owner, source).await, unknown);
        assert_eq!(archive.facts(source).await.len(), 1);
    }
    archive.finish().await;
}

#[tokio::test]
async fn a_disconnected_account_states_no_bookmark() {
    let archive = Archive::new().await;
    let (owner, bookmark) = archive.bookmark().await;
    let capture = archive
        .capture(owner, Some("What the browser showed."))
        .await;
    archive
        .execute("update x_archive.accounts set state = 'revoked'")
        .await;
    assert_eq!(archive.restate(owner, bookmark).await, state("unavailable"));
    assert_eq!(archive.facts(bookmark).await.len(), 1);
    // A captured post came from the user and not through the account.
    assert_eq!(archive.restate(owner, capture).await, state("stated"));

    // A token that has to be renewed takes nothing back.
    archive
        .execute("update x_archive.accounts set state = 'reauth_required'")
        .await;
    assert_eq!(archive.restate(owner, bookmark).await, state("stated"));
    archive.finish().await;
}

#[tokio::test]
async fn a_link_without_a_text_is_unavailable() {
    let archive = Archive::new().await;
    let owner = Uuid::now_v7();
    let source = Uuid::now_v7();
    sqlx::query(
        "insert into x_archive.explicit_sources (social_source_id, owner, provider_post_id, \
           acquisition, captured_at, first_issued_at) \
         values ($1, $2, $3, 'sent_link', now(), now())",
    )
    .bind(source)
    .bind(owner)
    .bind(POST)
    .execute(archive.pool())
    .await
    .expect("the link is stored");
    assert_eq!(archive.restate(owner, source).await, state("unavailable"));
    assert_eq!(archive.facts(source).await.len(), 0);
    archive.finish().await;
}

#[tokio::test]
async fn a_wrong_body_is_refused_and_other_peers_see_no_route() {
    let archive = Archive::new().await;
    let owner = Uuid::now_v7();
    let source = archive
        .capture(owner, Some("What the browser showed."))
        .await;
    let good = body(owner, "social", source);
    let mut extra: Value = serde_json::from_str(&good).expect("the body is JSON");
    extra["note"] = json!("x");
    for wrong in [
        String::new(),
        "{".to_owned(),
        json!({"owner": owner, "family": "social"}).to_string(),
        body(owner, "note", source),
        json!({"owner": owner, "family": "social", "source_id": POST}).to_string(),
        extra.to_string(),
    ] {
        let answer = archive.send(Method::POST, Some(LOOPBACK), wrong).await;
        assert_refused(&answer, 400, "x.library.invalid_request");
    }

    let unknown = archive
        .request(
            Method::POST,
            "/internal/nothing",
            Some(LOOPBACK),
            good.clone(),
        )
        .await;
    assert_refused(&unknown, 404, "x.route.not_found");
    for peer in [Some("192.0.2.7:40000"), Some("[2001:db8::7]:40000"), None] {
        for method in [Method::POST, Method::GET] {
            assert_eq!(archive.send(method, peer, good.clone()).await, unknown);
        }
    }
    assert_eq!(archive.facts(source).await.len(), 1);

    let mapped = archive
        .send(Method::POST, Some("[::ffff:127.0.0.1]:1"), good)
        .await;
    assert_eq!(mapped, state("stated"));
    archive.finish().await;
}

#[tokio::test]
async fn a_failed_database_asks_for_another_try() {
    let archive = Archive::new().await;
    archive.pool().close().await;
    let refused = archive.restate(Uuid::now_v7(), Uuid::now_v7()).await;
    assert_refused(&refused, 503, "x.archive.unavailable");
    assert_eq!(refused.1["retryable"], true);
    archive.finish().await;
}
