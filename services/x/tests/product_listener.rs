//! The compiled binary serves the product listener, also while no broker is reachable.

#![cfg(unix)]
#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use x_persistence::test_support::TestDatabase;

const HOST: &str = "127.0.0.1";

/// Stops the service also when an assertion fails.
struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn the_service_serves_the_read_routes_and_stops() {
    let database = TestDatabase::create()
        .await
        .expect("the test database is created");
    let (server, _) = TestDatabase::admin_url()
        .rsplit_once('/')
        .map(|(server, name)| (server.to_owned(), name.to_owned()))
        .expect("the url names a database");
    let port = std::net::TcpListener::bind((HOST, 0))
        .and_then(|probe| probe.local_addr())
        .expect("a free port")
        .port();
    let mut service = Service(
        Command::new(env!("CARGO_BIN_EXE_ratatoskr-x"))
            .env("RATATOSKR__ADMIN__LISTEN_ADDR", format!("{HOST}:0"))
            .env("RATATOSKR__API__LISTEN_ADDR", format!("{HOST}:{port}"))
            .env(
                "RATATOSKR__DATABASE__URL",
                format!("{server}/{}", database.name()),
            )
            .env("RATATOSKR__BUS__URL", format!("nats://{HOST}:9"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the binary launches"),
    );

    let base = format!("http://{HOST}:{port}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("a client");
    let started = Instant::now();
    let capabilities = loop {
        match client.get(format!("{base}/v1/capabilities")).send().await {
            Ok(answer) => break answer,
            Err(error) => assert!(
                started.elapsed() < Duration::from_secs(20),
                "the listener never answered: {error}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let capabilities: Value = capabilities.json().await.expect("JSON");
    assert_eq!(capabilities["service"], "x");
    let list: Value = client
        .get(format!("{base}/v1/x/posts"))
        .header(
            "x-ratatoskr-user-id",
            "018f0000-0000-7000-8000-000000000005",
        )
        .send()
        .await
        .expect("the route answers")
        .json()
        .await
        .expect("JSON");
    assert_eq!(list, json!({"items": [], "next_cursor": null}));
    // The process knows the address of its peer, so a caller on this host reaches the internal route.
    let restatement = client
        .post(format!("{base}/internal/library/restatements"))
        .json(&json!({
            "owner": "018f0000-0000-7000-8000-000000000005",
            "family": "social",
            "source_id": "018f0000-0000-7000-8000-000000000006"
        }))
        .send()
        .await
        .expect("the route answers");
    assert_eq!(restatement.status(), 404);
    let restatement: Value = restatement.json().await.expect("JSON");
    assert_eq!(restatement["code"], "x.library.source_not_found");
    // The operator routes are on their own listener.
    let ready = client
        .get(format!("{base}/health/ready"))
        .send()
        .await
        .expect("the listener answers");
    assert_eq!(ready.status(), 404);

    Command::new("kill")
        .args(["-TERM", &service.0.id().to_string()])
        .status()
        .expect("the signal is sent");
    let status = service.0.wait().expect("the service ends");
    assert!(status.success(), "{status}");
    database
        .cleanup()
        .await
        .expect("the test database is dropped");
}
