//! A private, authorization-enabled `nats-server` for the tests that need the deployed ACL: the X
//! stanza shipped in `deploy/nats/identity.conf`, an administrator that stands in for Edge, and a
//! Knowledge identity that may publish only the acknowledgement subject. [`Bus`] adds what Edge
//! provisions and a database, and [`Worker`] runs the bus tasks as the service does.

#![allow(
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "assertions in a test binary; each test binary uses a part of these helpers"
)]

use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use async_nats::jetstream;
use ratatoskr_service_runtime::{Readiness, Supervisor};
use ratatoskr_x::bus::{
    ACKS_DURABLE, ACKS_SUBJECT, REPORTS_DURABLE, REPORTS_SUBJECT, connect_bus, spawn_bus_tasks,
    spawn_outbox_upkeep,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use x_core::config::BusConfig;
use x_persistence::database::Database;
use x_persistence::removal_acknowledgement::ResendPolicy;
use x_persistence::test_support::TestDatabase;

pub(crate) const HOST: &str = "127.0.0.1";
pub(crate) const OWNER: &str = "user:018f0000-0000-7000-8000-000000000005";
pub(crate) const OTHER_OWNER: &str = "user:018f0000-0000-7000-8000-000000000006";
pub(crate) const COMMANDS_STREAM: &str = "ratatoskr_commands";
pub(crate) const EVENTS_STREAM: &str = "ratatoskr_events";
pub(crate) const COMMANDS_DURABLE: &str = "ratatoskr_x_browser_capture";
const REMOVAL: &str = "social.source.removed.v1";

/// The inbox prefix the test Knowledge identity connects under; its stanza lets it subscribe there
/// and nowhere else.
pub(crate) const KNOWLEDGE_INBOX_PREFIX: &str = "_INBOX_knowledge";

/// The public keys of the three identities a [`Enforcing`] broker knows.
pub(crate) struct Keys {
    pub(crate) x: nkeys::KeyPair,
    pub(crate) admin: nkeys::KeyPair,
    pub(crate) knowledge: nkeys::KeyPair,
}

impl Keys {
    pub(crate) fn new() -> Self {
        Self {
            x: nkeys::KeyPair::new_user(),
            admin: nkeys::KeyPair::new_user(),
            knowledge: nkeys::KeyPair::new_user(),
        }
    }
}

/// A private `nats-server` with `JetStream` whose users are the X stanza as shipped, an
/// administrator and the test Knowledge identity.
pub(crate) struct Enforcing {
    child: Child,
    port: u16,
    pub(crate) directory: PathBuf,
}

impl Enforcing {
    pub(crate) fn start(keys: &Keys) -> Self {
        let stanza = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/nats/identity.conf"
        ))
        .expect("deploy/nats/identity.conf is shipped");
        let stanza: String = stanza
            .lines()
            .map(|line| {
                if line.trim_start().starts_with("nkey:") {
                    format!("    nkey: {}", keys.x.public_key())
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let port = std::net::TcpListener::bind((HOST, 0))
            .expect("a probe listener")
            .local_addr()
            .expect("a local address")
            .port();
        let directory = std::env::temp_dir().join(format!(
            "ratatoskr-x-enforcing-{}",
            uuid::Uuid::now_v7().simple()
        ));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let config = format!(
            "listen: {HOST}:{port}\njetstream {{ store_dir: \"{store}\" }}\nauthorization {{\n  \
             users = [\n{stanza}\n    {{ nkey: {admin} }}\n    {{ nkey: {knowledge}, \
             permissions: {{ publish: {{ allow: [\"{ACKS_SUBJECT}\"] }}, \
             subscribe: {{ allow: [\"{KNOWLEDGE_INBOX_PREFIX}.>\"] }} }} }}\n  ]\n}}\n",
            store = directory.join("js").display(),
            admin = keys.admin.public_key(),
            knowledge = keys.knowledge.public_key(),
        );
        let config_path = directory.join("nats.conf");
        std::fs::write(&config_path, config).expect("the broker configuration is written");
        let child = Command::new("nats-server")
            .arg("-c")
            .arg(&config_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("nats-server is on PATH (CI copies it out of the NATS image)");
        let broker = Self {
            child,
            port,
            directory,
        };
        let listening = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            TcpStream::connect((HOST, port)).is_ok()
        });
        assert!(listening, "the enforcing broker starts listening");
        broker
    }

    pub(crate) fn url(&self) -> String {
        format!("nats://{HOST}:{}", self.port)
    }

    /// Writes the X seed where the service reads it and returns the path.
    pub(crate) fn write_seed(&self, name: &str, keys: &nkeys::KeyPair) -> PathBuf {
        let path = self.directory.join(name);
        std::fs::write(&path, keys.seed().expect("a seed")).expect("the seed is written");
        path
    }
}

impl Drop for Enforcing {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// The configuration of a durable as Edge writes it.
pub(crate) fn durable_config(durable: &str, filter: &str) -> jetstream::consumer::pull::Config {
    jetstream::consumer::pull::Config {
        durable_name: Some(durable.to_owned()),
        filter_subject: filter.to_owned(),
        ack_policy: jetstream::consumer::AckPolicy::Explicit,
        ack_wait: Duration::from_secs(30),
        ..jetstream::consumer::pull::Config::default()
    }
}

/// Creates what Edge creates: both streams and the three durables of the X identity.
///
/// The duplicate window of the events stream is 200 ms, so a test can see the second copy of a
/// message id in the stream. The production window is 120 s, which is why the production resend
/// delay defaults to 600 s.
pub(crate) async fn provision(edge: &jetstream::Context) {
    for (name, subjects, duplicate_window, durables) in [
        (
            COMMANDS_STREAM,
            "cmd.>",
            Duration::from_mins(2),
            vec![(COMMANDS_DURABLE, x_capture::COMMAND_SUBJECT)],
        ),
        (
            EVENTS_STREAM,
            "evt.>",
            Duration::from_millis(200),
            vec![
                (REPORTS_DURABLE, REPORTS_SUBJECT),
                (ACKS_DURABLE, ACKS_SUBJECT),
            ],
        ),
    ] {
        let stream = edge
            .create_stream(jetstream::stream::Config {
                name: name.to_owned(),
                subjects: vec![subjects.to_owned()],
                duplicate_window,
                ..jetstream::stream::Config::default()
            })
            .await
            .expect("the stream exists");
        for (durable, filter) in durables {
            stream
                .create_consumer(durable_config(durable, filter))
                .await
                .expect("the durable exists");
        }
    }
}

/// A provisioned broker, the connection of the service to it, and a database.
pub(crate) struct Bus {
    pub(crate) keys: Keys,
    pub(crate) broker: Enforcing,
    /// Edge's side: an identity without limits.
    pub(crate) edge: jetstream::Context,
    pub(crate) client: async_nats::Client,
    pub(crate) test: TestDatabase,
}

impl Bus {
    pub(crate) async fn start() -> Self {
        let keys = Keys::new();
        let broker = Enforcing::start(&keys);
        let admin = async_nats::ConnectOptions::with_nkey(keys.admin.seed().expect("a seed"))
            .connect(broker.url())
            .await
            .expect("Edge connects");
        let edge = jetstream::new(admin);
        provision(&edge).await;
        let client = connect_bus(&bus_config(&broker, &broker.write_seed("x.nkey", &keys.x)))
            .await
            .expect("the service connects under the X stanza");
        Self {
            keys,
            broker,
            edge,
            client,
            test: TestDatabase::create().await.expect("a disposable database"),
        }
    }

    pub(crate) fn database(&self) -> &Database {
        &self.test.database
    }

    /// Runs the relay, the three consumers and the upkeep of the outbox.
    pub(crate) fn run(&self, policy: ResendPolicy) -> Worker {
        let readiness = Readiness::new();
        let mut tasks = Supervisor::new(readiness.clone(), CancellationToken::new());
        spawn_outbox_upkeep(&mut tasks, self.database(), policy);
        let config = bus_config(&self.broker, std::path::Path::new("unused"));
        spawn_bus_tasks(&mut tasks, &self.client, self.database(), &config)
            .expect("the bus tasks start");
        Worker { tasks, readiness }
    }

    /// Publishes as Edge and returns the sequence in the stream.
    pub(crate) async fn publish(&self, subject: &str, body: String) -> u64 {
        self.edge
            .publish(subject.to_owned(), body.into())
            .await
            .expect("the message publishes")
            .await
            .expect("the broker stores the message")
            .sequence
    }

    /// Waits until `durable` of the events stream has settled every message up to `sequence`, and
    /// returns how many of them the broker delivered more than once.
    pub(crate) async fn settled(&self, durable: &str, sequence: u64) -> usize {
        let mut consumer: jetstream::consumer::Consumer<jetstream::consumer::pull::Config> = self
            .edge
            .get_consumer_from_stream(durable, EVENTS_STREAM)
            .await
            .expect("the durable exists");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let info = consumer.info().await.expect("the durable has info");
            if info.ack_floor.stream_sequence >= sequence && info.num_ack_pending == 0 {
                return info.num_redelivered;
            }
            assert!(
                Instant::now() < deadline,
                "{durable} never settled stream sequence {sequence}: {info:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// How many messages of `durable` have `outcome` in the inbox.
    pub(crate) async fn consumed(&self, durable: &str, outcome: &str) -> i64 {
        sqlx::query_scalar(
            "select count(*) from x_archive.inbox where consumer = $1 and outcome = $2",
        )
        .bind(durable)
        .bind(outcome)
        .fetch_one(self.database().pool())
        .await
        .expect("the inbox is readable")
    }

    pub(crate) async fn finish(self) {
        self.test
            .cleanup()
            .await
            .expect("cleanup drops the database");
    }
}

/// The running tasks. A dropped worker aborts them.
pub(crate) struct Worker {
    tasks: Supervisor,
    pub(crate) readiness: Readiness,
}

impl Worker {
    /// Stops every task after its unit of work.
    pub(crate) async fn stop(self) {
        self.tasks
            .drain(Duration::from_secs(10))
            .await
            .expect("every task stops within the window");
    }
}

pub(crate) fn bus_config(broker: &Enforcing, seed_path: &std::path::Path) -> BusConfig {
    BusConfig {
        url: broker.url(),
        nkey_seed_path: seed_path.display().to_string(),
        stream_name: COMMANDS_STREAM.to_owned(),
        consumer_name: COMMANDS_DURABLE.to_owned(),
        events_stream_name: EVENTS_STREAM.to_owned(),
    }
}

pub(crate) async fn wait_for(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A removal envelope for a social source of `OWNER`; the row id is the event id.
pub(crate) fn removal_envelope(id: Uuid) -> serde_json::Value {
    serde_json::json!({
        "event_id": id,
        "event_type": REMOVAL,
        "occurred_at": "2026-10-12T08:00:00Z",
        "producer": "ratatoskr-x",
        "aggregate_id": format!("social_source:{id}"),
        "correlation_id": format!("event:{id}"),
        "tenant_id": OWNER,
        "schema_version": 1,
        "payload": {"social_source_id": id, "reason": "retention_policy"},
    })
}

/// What Knowledge publishes: the envelope of CONTRACTS.md R5-11 rule 1.
pub(crate) struct Answer {
    pub(crate) acknowledged: Uuid,
    pub(crate) owner: &'static str,
    pub(crate) family: &'static str,
    pub(crate) outcome: &'static str,
    pub(crate) refusal: Option<&'static str>,
    pub(crate) producer: &'static str,
}

impl Answer {
    pub(crate) fn applied(acknowledged: Uuid) -> Self {
        Self {
            acknowledged,
            owner: OWNER,
            family: "social",
            outcome: "applied",
            refusal: None,
            producer: "ratatoskr-knowledge",
        }
    }

    pub(crate) fn refused(acknowledged: Uuid) -> Self {
        Self {
            outcome: "refused",
            refusal: Some("foreign_subject"),
            ..Self::applied(acknowledged)
        }
    }

    pub(crate) fn document(&self) -> String {
        let mut payload = serde_json::json!({
            "acknowledged_event_id": self.acknowledged,
            "family": self.family,
            "owner": self.owner,
            "subject": format!("social_source:{}", self.acknowledged),
            "outcome": self.outcome,
            "acknowledged_at": "2026-10-12T08:00:02Z",
        });
        if let (Some(refusal), Some(object)) = (self.refusal, payload.as_object_mut()) {
            object.insert("refusal".to_owned(), serde_json::Value::from(refusal));
        }
        serde_json::json!({
            "event_id": Uuid::now_v7(),
            "event_type": "knowledge.deletion.acknowledged.v1",
            "occurred_at": "2026-10-12T08:00:02Z",
            "producer": self.producer,
            "aggregate_id": format!("social_source:{}", self.acknowledged),
            "correlation_id": format!("event:{}", self.acknowledged),
            "causation_id": format!("event:{}", self.acknowledged),
            "tenant_id": self.owner,
            "schema_version": 1,
            "payload": payload,
        })
        .to_string()
    }
}
