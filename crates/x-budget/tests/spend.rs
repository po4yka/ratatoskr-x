//! The daily limit for paid reads holds before the request, across restarts and between workers.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use x_budget::gate::Clock;
use x_budget::spend::{ResourcePrices, Spend, SpendError, SpendGate};
use x_persistence::test_support::TestDatabase;

struct MovableClock(Mutex<DateTime<Utc>>);

impl MovableClock {
    fn at(instant: &str) -> Arc<Self> {
        Arc::new(Self(Mutex::new(instant.parse().expect("a fixed instant"))))
    }

    fn move_to(&self, instant: &str) {
        *self.0.lock().expect("an uncontended clock") = instant.parse().expect("a fixed instant");
    }
}

impl Clock for MovableClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().expect("an uncontended clock")
    }
}

const fn spend(posts: i64, cost_microusd: i64) -> Spend {
    Spend {
        posts,
        cost_microusd,
    }
}

#[test]
fn the_worst_case_counts_an_author_and_four_media_for_each_post() {
    let mut prices = ResourcePrices {
        post_microusd: 1_000,
        user_microusd: 10_000,
        media_microusd: None,
    };
    assert_eq!(prices.worst_case(100), spend(100, 1_100_000));
    prices.media_microusd = Some(5_000);
    assert_eq!(prices.worst_case(100), spend(100, 3_100_000));
}

#[tokio::test]
async fn either_limit_refuses_and_charges_nothing() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = MovableClock::at("2026-12-24T23:10:00Z");
    let by_posts = SpendGate::new(test.database.clone(), spend(100, 1_000), clock.clone());
    let _kept = by_posts.reserve(spend(100, 10)).await.expect("fits");
    let refused = by_posts.reserve(spend(1, 1)).await;
    let by_money = SpendGate::new(test.database.clone(), spend(1_000, 10), clock);
    let refused_money = by_money.reserve(spend(1, 1)).await;
    let used = by_money.used_today().await.expect("the count is readable");
    test.cleanup().await.expect("cleanup drops the database");

    let midnight: DateTime<Utc> = "2026-12-25T00:00:00Z".parse().expect("a fixed instant");
    for refusal in [refused, refused_money] {
        match refusal {
            Err(SpendError::LimitReached { resets_at }) => assert_eq!(resets_at, midnight),
            other => panic!("the limit must refuse, got {other:?}"),
        }
    }
    assert_eq!(used, spend(100, 10), "a refusal charges nothing");
}

#[tokio::test]
async fn a_restart_keeps_the_count_and_the_next_day_starts_again() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = MovableClock::at("2026-12-24T10:00:00Z");
    let limit = spend(100, 1_000);
    let first = SpendGate::new(test.database.clone(), limit, clock.clone());
    let _lost_answer = first.reserve(spend(100, 500)).await.expect("fits");
    drop(first);

    let restarted = SpendGate::new(test.database.clone(), limit, clock.clone());
    let same_day = restarted.reserve(spend(1, 1)).await;
    clock.move_to("2026-12-25T00:00:00Z");
    let next_day = restarted.reserve(spend(100, 500)).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(matches!(same_day, Err(SpendError::LimitReached { .. })));
    assert!(next_day.is_ok(), "the next UTC day has its own limit");
}

#[tokio::test]
async fn concurrent_workers_never_exceed_the_limit() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = MovableClock::at("2026-12-24T10:00:00Z");
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..12 {
        // A gate of its own for each worker, as in another process.
        let gate = SpendGate::new(test.database.clone(), spend(50, 1_000), clock.clone());
        workers.spawn(async move { gate.reserve(spend(10, 1)).await.is_ok() });
    }
    let accepted = workers
        .join_all()
        .await
        .into_iter()
        .filter(|ok| *ok)
        .count();
    let used = SpendGate::new(test.database.clone(), spend(50, 1_000), clock)
        .used_today()
        .await
        .expect("the count is readable");
    test.cleanup().await.expect("cleanup drops the database");

    assert_eq!(accepted, 5);
    assert_eq!(used, spend(50, 5));
}

#[tokio::test]
async fn settling_replaces_the_worst_case_on_the_day_that_was_charged() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let clock = MovableClock::at("2026-12-24T23:59:59Z");
    let gate = SpendGate::new(test.database.clone(), spend(100, 1_000), clock.clone());
    let page = gate.reserve(spend(100, 1_000)).await.expect("fits");
    clock.move_to("2026-12-25T00:00:01Z");
    gate.settle(page, spend(7, 70)).await.expect("settles");
    let next_day = gate.used_today().await.expect("readable");
    clock.move_to("2026-12-24T23:59:59Z");
    let charged_day = gate.used_today().await.expect("readable");
    test.cleanup().await.expect("cleanup drops the database");

    assert_eq!(charged_day, spend(7, 70));
    assert_eq!(next_day, Spend::default());
}
