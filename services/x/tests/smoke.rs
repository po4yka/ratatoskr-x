//! The compiled binary starts against a real database and broker, serves the process-state
//! endpoints, takes SIGTERM and stops cleanly, preserves a link without the public-capture
//! credential, serves while the broker is down, and leaves readiness without stopping while a bus
//! task or the outbox relay does not work.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_nats::jetstream;
use ratatoskr_x::bus::ACKS_SUBJECT;
use support::{Answer, removal_envelope};
use x_persistence::test_support::TestDatabase;

mod support;

const HOST: &str = "127.0.0.1";
const REPORTS_DURABLE: &str = "ratatoskr_x_extractor_reports";
const DELETION_ACKS_DURABLE: &str = "ratatoskr_x_deletion_acks";

/// Grabs an ephemeral port by binding and immediately releasing it.
fn free_port() -> u16 {
    std::net::TcpListener::bind((HOST, 0))
        .expect("a probe listener")
        .local_addr()
        .expect("a local address")
        .port()
}

/// Waits until the port accepts connections, bounded by ten seconds.
fn wait_for_port(port: u16) -> bool {
    for _ in 0..100 {
        if TcpStream::connect((HOST, port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Sends one HTTP request over a fresh connection and returns the raw response text.
fn http_get(port: u16, path: &str) -> String {
    let mut stream = TcpStream::connect((HOST, port)).expect("the service accepts connections");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("the request is written");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("the response is readable");
    response
}

/// The status line of `path`, or `None` while the service is not reachable.
fn try_status(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect((HOST, port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    response.lines().next().map(str::to_owned)
}

/// Waits for the child to exit by itself, killing it after `limit`.
fn wait_for_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("the child can be polled") {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// What one service instance needs from the test broker.
struct Broker {
    nats_url: String,
    seed_path: PathBuf,
    token_path: PathBuf,
    consumer: String,
}

impl Broker {
    fn files(&self) {
        let seed = nkeys::KeyPair::new_user().seed().expect("a test NKey seed");
        std::fs::write(&self.seed_path, seed).expect("the test NKey seed is written");
        std::fs::write(&self.token_path, "app-only-smoke-token\n")
            .expect("the test bearer token is written");
    }

    fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.seed_path);
        let _ = std::fs::remove_file(&self.token_path);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the smoke binary chooses its isolated JetStream endpoint"
)]
fn nats_url() -> String {
    std::env::var("X_TEST_NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:14224".to_owned())
}

async fn connect_anonymous(url: &str) -> async_nats::Client {
    async_nats::connect(url)
        .await
        .expect("the test broker connects")
}

/// Provisions what Edge provisions in production: both streams, this instance's command durable
/// and the shared extractor-report durable.
async fn provision(client: async_nats::Client, consumer: &str) -> jetstream::stream::Stream {
    let context = jetstream::new(client);
    let commands = context
        .get_or_create_stream(jetstream::stream::Config {
            name: "ratatoskr_commands".to_owned(),
            subjects: vec!["cmd.>".to_owned()],
            ..jetstream::stream::Config::default()
        })
        .await
        .expect("the command stream exists");
    commands
        .get_or_create_consumer(
            consumer,
            jetstream::consumer::pull::Config {
                durable_name: Some(consumer.to_owned()),
                filter_subject: "cmd.x.capture.requested.v1".to_owned(),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(30),
                ..jetstream::consumer::pull::Config::default()
            },
        )
        .await
        .expect("the X command durable exists");
    let events = context
        .get_or_create_stream(jetstream::stream::Config {
            name: "ratatoskr_events".to_owned(),
            subjects: vec!["evt.>".to_owned()],
            ..jetstream::stream::Config::default()
        })
        .await
        .expect("the event stream exists");
    events
        .get_or_create_consumer(
            REPORTS_DURABLE,
            jetstream::consumer::pull::Config {
                durable_name: Some(REPORTS_DURABLE.to_owned()),
                filter_subject: "evt.platform.operation.reported.v1".to_owned(),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(30),
                ..jetstream::consumer::pull::Config::default()
            },
        )
        .await
        .expect("the extractor-report durable exists");
    events
        .get_or_create_consumer(
            DELETION_ACKS_DURABLE,
            jetstream::consumer::pull::Config {
                durable_name: Some(DELETION_ACKS_DURABLE.to_owned()),
                filter_subject: "evt.knowledge.deletion.acknowledged.v1".to_owned(),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(30),
                ..jetstream::consumer::pull::Config::default()
            },
        )
        .await
        .expect("the deletion-acknowledgement durable exists");
    commands
}

/// A proxy that serves nothing and records the target of every connection that would have left
/// the machine. The service answers to it because the environment names it as the HTTPS proxy.
struct OutboundTrap {
    url: String,
    targets: Arc<Mutex<Vec<String>>>,
}

impl OutboundTrap {
    /// The one trap of this test binary.
    fn get() -> &'static Self {
        static TRAP: OnceLock<OutboundTrap> = OnceLock::new();
        TRAP.get_or_init(|| {
            let listener = std::net::TcpListener::bind((HOST, 0)).expect("the trap listens");
            let address = listener.local_addr().expect("a local address");
            let targets = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&targets);
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut head = [0_u8; 512];
                    let read = stream.read(&mut head).unwrap_or_default();
                    let request = String::from_utf8_lossy(head.get(..read).unwrap_or_default());
                    let target = request.lines().next().unwrap_or_default().to_owned();
                    seen.lock().expect("an uncontended list").push(target);
                }
            });
            Self {
                url: format!("http://{address}"),
                targets,
            }
        })
    }

    fn targets(&self) -> Vec<String> {
        self.targets.lock().expect("an uncontended list").clone()
    }
}

fn spawn_service(database: &TestDatabase, broker: &Broker, port: u16, with_token: bool) -> Child {
    let base = TestDatabase::admin_url()
        .rsplit_once('/')
        .map(|(base, _)| base.to_owned())
        .expect("the url has a database path");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ratatoskr-x"));
    command
        .env("RATATOSKR__ADMIN__LISTEN_ADDR", format!("{HOST}:{port}"))
        .env("RATATOSKR__API__LISTEN_ADDR", format!("{HOST}:0"))
        .env(
            "RATATOSKR__DATABASE__URL",
            format!("{base}/{}", database.name()),
        )
        .env("RATATOSKR__TELEMETRY__LOG_FORMAT", "json")
        .env("RATATOSKR__BUS__URL", &broker.nats_url)
        .env("RATATOSKR__BUS__NKEY_SEED_PATH", &broker.seed_path)
        .env("RATATOSKR__BUS__CONSUMER_NAME", &broker.consumer)
        // Nothing listens there: a provider call fails at once and never leaves the machine.
        .env(
            "RATATOSKR__PUBLIC_CAPTURE__API_BASE_URL",
            format!("https://{HOST}:9"),
        )
        .env("RUST_LOG", "warn")
        .env("HTTPS_PROXY", &OutboundTrap::get().url)
        .env("NO_PROXY", HOST)
        .env_remove("https_proxy")
        .env_remove("no_proxy")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if with_token {
        command
            .env(
                "RATATOSKR__PUBLIC_CAPTURE__BEARER_TOKEN_PATH",
                &broker.token_path,
            )
            .env("RATATOSKR__PUBLIC_CAPTURE__POST_PRICE_MICROUSD", "5000")
            .env("RATATOSKR__PUBLIC_CAPTURE__USER_PRICE_MICROUSD", "10000")
            .env("RATATOSKR__LIVE_BOOKMARKS__DAILY_POST_LIMIT", "10")
            .env(
                "RATATOSKR__LIVE_BOOKMARKS__DAILY_COST_LIMIT_MICROUSD",
                "150000",
            );
    }
    command.spawn().expect("the binary launches")
}

/// Waits until `/health/ready` answers with `status` and returns the response.
fn wait_for_readiness(port: u16, status: u16) -> String {
    let started = Instant::now();
    loop {
        let response = http_get(port, "/health/ready");
        if response.starts_with(&format!("HTTP/1.1 {status}")) {
            return response;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "readiness never answered {status}:\n{response}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sends SIGTERM and expects a clean end.
fn terminate(mut child: Child) {
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("SIGTERM is delivered");
    let status = wait_for_exit(&mut child, Duration::from_secs(30)).expect("the service stops");
    assert!(status.success(), "graceful shutdown exits zero: {status:?}");
}

fn broker(label: &str) -> Broker {
    let suffix = uuid::Uuid::now_v7().simple();
    Broker {
        nats_url: nats_url(),
        seed_path: std::env::temp_dir().join(format!("ratatoskr-x-smoke-{suffix}.nkey")),
        token_path: std::env::temp_dir().join(format!("ratatoskr-x-smoke-{suffix}.token")),
        consumer: format!("x_browser_capture_{label}_{suffix}"),
    }
}

#[tokio::test]
async fn service_serves_health_endpoints_until_sigterm() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let broker = broker("health");
    provision(connect_anonymous(&broker.nats_url).await, &broker.consumer).await;
    broker.files();
    let port = free_port();
    let child = spawn_service(&database, &broker, port, true);

    assert!(wait_for_port(port), "the service starts listening");

    let live = http_get(port, "/health/live");
    assert!(
        live.starts_with("HTTP/1.1 200"),
        "liveness answers 200:\n{live}"
    );
    assert!(
        live.contains("\"live\""),
        "liveness reports its state:\n{live}"
    );
    let ready = wait_for_readiness(port, 200);
    for check in ["lifecycle", "bus", "outbox", "public_capture"] {
        assert!(
            ready.contains(&format!("\"{check}\"")),
            "readiness names the {check} check:\n{ready}"
        );
    }

    let version = http_get(port, "/version");
    assert!(
        version.contains("ratatoskr-x"),
        "version names the service:\n{version}"
    );

    let metrics = http_get(port, "/metrics");
    assert!(
        metrics
            .to_ascii_lowercase()
            .contains("text/plain; version=0.0.4"),
        "metrics serve prometheus exposition:\n{metrics}"
    );

    let pid = child.id().to_string();
    Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("SIGTERM is delivered");
    let output = child.wait_with_output().expect("the process waits");
    assert!(
        output.status.success(),
        "graceful shutdown exits zero: {:?}\nstderr:\n{}\nstdout:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );

    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
}

/// Seeds a captured link that waits for the worker.
async fn seed_link(database: &TestDatabase) -> uuid::Uuid {
    let capture = uuid::Uuid::now_v7();
    sqlx::query(
        "insert into x_archive.explicit_captures \
         (capture_id, command_id, operation_id, owner, provider_post_id, original_permalink, \
          captured_at, issued_at, acquisition, saved_authority) \
         values ($1, $1::text, $1, $1, '1', 'https://x.com/i/status/1', now(), now(), \
                 'sent_link', 'explicit_user_capture')",
    )
    .bind(capture)
    .execute(database.database.pool())
    .await
    .expect("the capture seeds");
    capture
}

/// Waits until the worker has brought the capture to `condition`.
async fn wait_for_capture(database: &TestDatabase, capture: uuid::Uuid, condition: &'static str) {
    let started = Instant::now();
    loop {
        let reached: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {condition} from x_archive.explicit_captures where capture_id = $1"
        )))
        .bind(capture)
        .fetch_one(database.database.pool())
        .await
        .expect("the capture is readable");
        if reached {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the worker never reached: {condition}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The command stream is shared, so any service instance here can receive a capture that another
/// suite left behind. A due capture of its own makes the worker call the provider in every run.
#[tokio::test]
async fn the_capture_worker_never_calls_the_real_provider() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let broker = broker("offline");
    provision(connect_anonymous(&broker.nats_url).await, &broker.consumer).await;
    broker.files();
    let port = free_port();
    let mut child = spawn_service(&database, &broker, port, true);
    assert!(wait_for_port(port), "the service starts listening");
    let capture = seed_link(&database).await;

    wait_for_capture(&database, capture, "attempts > 0").await;

    let _ = child.kill();
    let _ = child.wait();
    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
    let targets = OutboundTrap::get().targets();
    assert!(
        targets.is_empty(),
        "the tests left the machine: {targets:?}"
    );
}

/// The owner sets up the paid key later. Until then a link is saved without a text.
#[tokio::test]
async fn without_the_public_capture_credential_the_service_runs_and_preserves_a_link() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let broker = broker("no_token");
    provision(connect_anonymous(&broker.nats_url).await, &broker.consumer).await;
    broker.files();
    let port = free_port();
    let child = spawn_service(&database, &broker, port, false);
    assert!(wait_for_port(port), "the service starts listening");
    let capture = seed_link(&database).await;

    wait_for_capture(
        &database,
        capture,
        "status = 'resolved' and exists (select from x_archive.explicit_sources \
          where text is null)",
    )
    .await;
    wait_for_readiness(port, 200);

    terminate(child);
    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
}

#[tokio::test]
async fn the_service_serves_and_waits_while_the_broker_is_down() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let mut broker = broker("no_broker");
    broker.nats_url = format!("nats://{HOST}:{}", free_port());
    broker.files();
    let port = free_port();
    let child = spawn_service(&database, &broker, port, true);

    assert!(wait_for_port(port), "the service starts listening");
    let started = Instant::now();
    loop {
        let ready = http_get(port, "/health/ready");
        assert!(ready.starts_with("HTTP/1.1 503"), "{ready}");
        if ready.contains(r#"{"name":"bus","ready":false,"reason":"disconnected"}"#) {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(15), "{ready}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(http_get(port, "/health/live").starts_with("HTTP/1.1 200"));

    terminate(child);
    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
}

#[tokio::test]
async fn a_bus_task_that_stops_withdraws_readiness_and_starts_again() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let broker = broker("lifecycle");
    let commands = provision(connect_anonymous(&broker.nats_url).await, &broker.consumer).await;
    broker.files();
    let port = free_port();
    let child = spawn_service(&database, &broker, port, true);
    assert!(wait_for_port(port), "the service starts listening");
    wait_for_readiness(port, 200);

    commands
        .delete_consumer(&broker.consumer)
        .await
        .expect("the durable is deleted");
    let failed = wait_for_readiness(port, 503);
    assert!(
        failed.contains(&format!(
            r#"{{"name":"{}","ready":false,"reason":"restarting"}}"#,
            broker.consumer
        )),
        "{failed}"
    );

    provision(connect_anonymous(&broker.nats_url).await, &broker.consumer).await;
    wait_for_readiness(port, 200);

    terminate(child);
    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
}

/// The subject the scenario withholds and later restores.
const WITHHELD_SUBJECT: &str = "evt.social.source.captured.v1";

/// The shipped X stanza (`deploy/nats/identity.conf`, byte-equal to Platform's), which the
/// authorized-broker scenario enforces as it is.
fn shipped_stanza() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/nats/identity.conf"
    ))
    .expect("deploy/nats/identity.conf is shipped")
}

/// A private `nats-server` with `JetStream` and nkey authorization, as the deployed broker has.
struct AuthorizedBroker {
    child: Child,
    port: u16,
    config_path: PathBuf,
    store: PathBuf,
    x_public: String,
    admin_public: String,
    consumer: String,
}

impl AuthorizedBroker {
    /// The shipped X stanza with this instance's public key and durable name and, when
    /// `withhold_captured` is set, without the captured-fact subject.
    fn config(&self, withhold_captured: bool) -> String {
        let stanza = shipped_stanza()
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter(|line| !(withhold_captured && line.contains(WITHHELD_SUBJECT)))
            .map(|line| {
                if line.trim_start().starts_with("nkey:") {
                    format!("    nkey: {}", self.x_public)
                } else {
                    line.replace("ratatoskr_x_browser_capture", &self.consumer)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "listen: 127.0.0.1:{port}\njetstream {{ store_dir: \"{store}\" }}\nauthorization {{\n  \
             users = [\n{stanza}\n    {{ nkey: {admin} }}\n  ]\n}}\n",
            port = self.port,
            store = self.store.display(),
            admin = self.admin_public,
        )
    }

    fn start(x_public: &str, admin_public: &str, consumer: &str) -> Self {
        let suffix = uuid::Uuid::now_v7().simple();
        let port = free_port();
        let store = std::env::temp_dir().join(format!("ratatoskr-x-smoke-js-{suffix}"));
        let config_path = std::env::temp_dir().join(format!("ratatoskr-x-smoke-{suffix}.conf"));
        let mut broker = Self {
            // A placeholder replaced below; the child is started only after the config exists.
            child: Command::new("true").spawn().expect("a placeholder child"),
            port,
            config_path,
            store,
            x_public: x_public.to_owned(),
            admin_public: admin_public.to_owned(),
            consumer: consumer.to_owned(),
        };
        let _ = broker.child.wait();
        std::fs::write(&broker.config_path, broker.config(true))
            .expect("the broker configuration is written");
        broker.child = Command::new("nats-server")
            .arg("-c")
            .arg(&broker.config_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("nats-server is on PATH (CI copies it out of the NATS image)");
        assert!(
            wait_for_port(port),
            "the authorized broker starts listening"
        );
        broker
    }

    fn url(&self) -> String {
        format!("nats://{HOST}:{}", self.port)
    }

    /// Rewrites the X stanza and asks the running server to reload it.
    fn set_captured_allowed(&self, allowed: bool) {
        std::fs::write(&self.config_path, self.config(!allowed))
            .expect("the broker configuration is rewritten");
        Command::new("kill")
            .args(["-HUP", &self.child.id().to_string()])
            .status()
            .expect("the reload signal is delivered");
    }
}

impl Drop for AuthorizedBroker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.config_path);
        let _ = std::fs::remove_dir_all(&self.store);
    }
}

/// Backs every unpublished outbox row off to "now", as if its backoff had elapsed, and returns
/// the highest attempt count and whether one row is still unpublished.
async fn outbox_progress(database: &TestDatabase) -> (i32, bool) {
    sqlx::query("update x_archive.outbox set next_attempt_at = now() where published_at is null")
        .execute(database.database.pool())
        .await
        .expect("the backoff is cleared");
    sqlx::query_as(
        "select coalesce(max(attempt_count), 0), bool_or(published_at is null) \
           from x_archive.outbox",
    )
    .fetch_one(database.database.pool())
    .await
    .map(|(attempts, pending): (i32, Option<bool>)| (attempts, pending.unwrap_or(false)))
    .expect("the outbox is readable")
}

#[tokio::test]
async fn readiness_follows_the_relay() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let x_seed = nkeys::KeyPair::new_user();
    let admin_seed = nkeys::KeyPair::new_user();
    let consumer = format!("x_browser_capture_relay_{}", uuid::Uuid::now_v7().simple());
    let authorized =
        AuthorizedBroker::start(&x_seed.public_key(), &admin_seed.public_key(), &consumer);
    let admin = async_nats::ConnectOptions::with_nkey(admin_seed.seed().expect("a seed"))
        .connect(authorized.url())
        .await
        .expect("the provisioning identity connects");
    let broker = Broker {
        nats_url: authorized.url(),
        seed_path: std::env::temp_dir()
            .join(format!("ratatoskr-x-relay-{}.nkey", uuid::Uuid::now_v7())),
        token_path: std::env::temp_dir()
            .join(format!("ratatoskr-x-relay-{}.token", uuid::Uuid::now_v7())),
        consumer,
    };
    provision(admin, &broker.consumer).await;
    std::fs::write(&broker.seed_path, x_seed.seed().expect("a seed")).expect("the seed is written");
    std::fs::write(&broker.token_path, "app-only-smoke-token\n").expect("the token is written");
    let port = free_port();
    let mut child = spawn_service(&database, &broker, port, true);

    assert!(wait_for_port(port), "the service starts listening");
    wait_for_readiness(port, 200);

    // A captured fact the X identity is not allowed to publish: the broker never acknowledges it.
    sqlx::query(
        "insert into x_archive.outbox (message_id, subject, payload) \
         values ($1, 'evt.social.source.captured.v1', '{}'::jsonb)",
    )
    .bind(uuid::Uuid::now_v7())
    .execute(database.database.pool())
    .await
    .expect("the outbox row seeds");

    let refused = Instant::now();
    loop {
        let (attempts, _) = outbox_progress(&database).await;
        let status = try_status(port, "/health/ready");
        if attempts < 3 {
            assert_eq!(
                status.as_deref(),
                Some("HTTP/1.1 200 OK"),
                "{attempts} refusals are not yet a pattern"
            );
        }
        if status.as_deref() == Some("HTTP/1.1 503 Service Unavailable") {
            assert!(attempts >= 3, "unready after only {attempts} refusals");
            break;
        }
        assert!(
            refused.elapsed() < Duration::from_secs(90),
            "readiness never went false after {attempts} refusals"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(
        child.try_wait().expect("the child can be polled").is_none(),
        "an unhealthy relay never stops the process"
    );

    // Restore the stanza; the relay publishes the held row and readiness returns.
    authorized.set_captured_allowed(true);
    let restored = Instant::now();
    loop {
        let (_, pending) = outbox_progress(&database).await;
        if !pending && try_status(port, "/health/ready").as_deref() == Some("HTTP/1.1 200 OK") {
            break;
        }
        assert!(
            restored.elapsed() < Duration::from_secs(90),
            "readiness never returned after the stanza was restored"
        );
        std::thread::sleep(Duration::from_millis(250));
    }

    terminate(child);
    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
}

/// The value of one unlabelled series in a Prometheus exposition.
fn series(metrics: &str, name: &str) -> Option<f64> {
    metrics.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == name).then(|| value.trim().parse().ok())?
    })
}

fn body_of(response: &str) -> &str {
    response.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

/// Waits until `x_unacknowledged_tombstones` shows `count` and returns the age gauge beside it.
fn wait_for_unacknowledged(port: u16, count: f64) -> f64 {
    let started = Instant::now();
    loop {
        let metrics = http_get(port, "/metrics");
        let body = body_of(&metrics);
        if series(body, "x_unacknowledged_tombstones") == Some(count) {
            return series(body, "x_oldest_unacknowledged_tombstone_age_seconds")
                .unwrap_or_else(|| panic!("the age gauge is served beside the count:\n{body}"));
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "x_unacknowledged_tombstones never showed {count}:\n{body}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// XR-021 CONTRACTS.md R5-11: a removal Knowledge never answers keeps X ready, and the two
/// gauges show it until the acknowledgement arrives.
#[tokio::test]
async fn readiness_ignores_an_unanswered_removal_and_the_gauges_follow_it() {
    let database = TestDatabase::create().await.expect("a disposable database");
    let x_seed = nkeys::KeyPair::new_user();
    let admin_seed = nkeys::KeyPair::new_user();
    let consumer = format!("x_browser_capture_gauges_{}", uuid::Uuid::now_v7().simple());
    let authorized =
        AuthorizedBroker::start(&x_seed.public_key(), &admin_seed.public_key(), &consumer);
    let admin = async_nats::ConnectOptions::with_nkey(admin_seed.seed().expect("a seed"))
        .connect(authorized.url())
        .await
        .expect("the provisioning identity connects");
    let broker = Broker {
        nats_url: authorized.url(),
        seed_path: std::env::temp_dir()
            .join(format!("ratatoskr-x-gauges-{}.nkey", uuid::Uuid::now_v7())),
        token_path: std::env::temp_dir()
            .join(format!("ratatoskr-x-gauges-{}.token", uuid::Uuid::now_v7())),
        consumer,
    };
    provision(admin.clone(), &broker.consumer).await;
    std::fs::write(&broker.seed_path, x_seed.seed().expect("a seed")).expect("the seed is written");
    std::fs::write(&broker.token_path, "app-only-smoke-token\n").expect("the token is written");
    let port = free_port();
    let child = spawn_service(&database, &broker, port, true);
    assert!(wait_for_port(port), "the service starts listening");
    wait_for_readiness(port, 200);

    let removal = uuid::Uuid::now_v7();
    sqlx::query(
        "insert into x_archive.outbox (message_id, subject, payload) \
         values ($1, 'evt.social.source.removed.v1', $2)",
    )
    .bind(removal)
    .bind(removal_envelope(removal))
    .execute(database.database.pool())
    .await
    .expect("the removal seeds");

    let age = wait_for_unacknowledged(port, 1.0);
    assert!(age >= 0.0, "the age is not negative");
    // Knowledge stays silent: the removal is published, kept, and the service stays ready.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        try_status(port, "/health/ready").as_deref(),
        Some("HTTP/1.1 200 OK"),
        "an unanswered removal never makes the service unready"
    );
    let (published, acknowledged): (bool, bool) = sqlx::query_as(
        "select published_at is not null, acknowledged_at is not null \
           from x_archive.outbox where message_id = $1",
    )
    .bind(removal)
    .fetch_one(database.database.pool())
    .await
    .expect("the row is readable");
    assert!(published && !acknowledged, "published and still waiting");

    jetstream::new(admin)
        .publish(ACKS_SUBJECT, Answer::applied(removal).document().into())
        .await
        .expect("the acknowledgement publishes")
        .await
        .expect("the broker stores the acknowledgement");
    wait_for_unacknowledged(port, 0.0);
    assert_eq!(
        try_status(port, "/health/ready").as_deref(),
        Some("HTTP/1.1 200 OK")
    );

    terminate(child);
    database
        .cleanup()
        .await
        .expect("cleanup drops the database");
    broker.cleanup();
}
