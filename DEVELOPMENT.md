# Developing Ratatoskr X

> Status: Active. Last reviewed: 2026-12-23

The service is a Rust workspace with typed configuration, structured telemetry, process-state endpoints, and the first-version `x_archive` schema. The official OAuth 2.0 Authorization Code connection with PKCE — encrypted credential envelopes, rotation-aware refresh with reuse detection, revocation, scope auditing — and classed durable per-account API budget gates are implemented. Official-payload post normalization, complete bookmark snapshots with durable checkpoints, atomic authority, and observed removals, the paid official bookmark source with its daily limit in posts and money and the `ratatoskr-x-bookmarks` command, safe frequent partial bookmark scans that stop at known bookmarks, bounded budget use, gap escalation, and full-snapshot drift repair evidence, native folder-membership snapshots, the owner-scoped explicit browser-capture lane (NATS consumer, public app-only resolution worker, exactly-once operation reports), complete-envelope outbox facts with one JetStream relay, linked-article report consumption, exact Knowledge completion linkage, the bounded compliance revalidation/takedown application service, and separately consented idempotent bookmark add/remove with an official HTTP adapter are implemented. No external runtime/API/UI surface invokes write-back; the OAuth connection, the bookmark and folder sync, the compliance HTTP adapter, a periodic scheduler and Knowledge completion consumption are also not wired into the running service.

## Toolchain

Rust/Tokio pinned by `rust-toolchain.toml` (1.100.1), axum for the admin listener, SQLx/PostgreSQL without the migrate feature — `schema.sql` is edited in place while development status forbids migrations. Reqwest/Rustls carries the OAuth token adapter behind recorded provider fixtures served by WireMock in tests; AES-256-GCM encrypts credentials under an environment-provided key; pure normalization of official API payloads lives in `crates/x-normalize` with no I/O dependencies; `async-nats` carries the JetStream consumers and the outbox relay. The suites use the PostgreSQL and NATS containers below, not testcontainers.

## Code size limits

`clippy.toml` beside the manifest carries the limits: msrv 1.100, function-length threshold 100, argument threshold 7, nesting threshold 5, and a disallowed-methods rule that reserves `std::env::var` for `x_core::config`. The one limit clippy cannot express — file length — is the 850-line ratchet step in `.github/workflows/ci.yml`. The numbers follow `ratatoskr-workspace/docs/QUALITY_GATES.md`; each sits at the worst case the sibling trees measured, so a regression fails and finished work does not.

## The gate

Run it locally exactly as `.github/workflows/ci.yml` runs it. Integration tests need a PostgreSQL 17 cluster with ICU collation, and the `ratatoskr-x` suite needs a NATS broker with JetStream. Start one disposable container of each and export the URLs:

```bash
docker run -d --name ratatoskr-x-pg -p 5432:5432 \
  -e POSTGRES_USER=x -e POSTGRES_PASSWORD=x -e POSTGRES_DB=x \
  -e POSTGRES_INITDB_ARGS="--locale-provider=icu --icu-locale=und-x-icu --encoding=UTF8" \
  postgres:17
export X_TEST_DATABASE_URL=postgres://x:x@127.0.0.1:5432/x
docker run -d --name ratatoskr-x-nats -p 14224:4222 nats:2.15.4-alpine --jetstream
export X_TEST_NATS_URL=nats://127.0.0.1:14224
```

### Rust — also the CI gate

```bash
cargo fetch --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo build --workspace --locked --release
```

`cargo deny --locked check` runs in its own `deny` job in the same workflow, not in the gate above,
so a new RustSec advisory cannot hide a clippy or test failure behind it.

The `artifact` job builds the `Dockerfile` on `linux/arm64` and runs both programs once. To repeat it on your
machine: `docker build --build-arg RATATOSKR_GIT_SHA=local -t ratatoskr-x:ci .`, then
`bash .github/scripts/smoke-artifact.sh ratatoskr-x:ci local`.

### Broker fixture and public-capture credential

The X service needs three Edge-preprovisioned durables: `ratatoskr_x_browser_capture` on `ratatoskr_commands`, filtered to `cmd.x.capture.requested.v1`, `ratatoskr_x_extractor_reports` on `ratatoskr_events`, filtered to `evt.platform.operation.reported.v1` with explicit acks and a 30 second ack wait, and `ratatoskr_x_deletion_acks` on `ratatoskr_events`, filtered to `evt.knowledge.deletion.acknowledged.v1` with explicit acks and a 30 second ack wait (Knowledge's acknowledgement of a removal, `RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS` and `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS` set how long X waits before it publishes an unacknowledged removal again). In deployment configure `RATATOSKR__BUS__URL` and the absolute `RATATOSKR__BUS__NKEY_SEED_PATH`; do not put an NKey seed in an environment value or a URL. The service only opens and validates the durables, and it is not ready until both streams and all three durables exist; `services/x/tests/smoke.rs` shows the exact configuration.

The service starts without a key of X. `RATATOSKR__PUBLIC_CAPTURE__BEARER_TOKEN_PATH`, the absolute path of a file holding an app-only X API bearer token, turns on the paid read of a captured link, and the prices and daily limits of [`explicit-capture`](docs/specs/explicit-capture.md#configuration) are then required (exit code 78). The token is external: an X developer app with read access must be provisioned by the owner. Tests never need it; they serve the X API from `wiremock`, and from a loopback HTTPS fake with a throwaway CA (`x_sync::test_support`, enabled by the `test-support` feature of `ratatoskr-x-sync` and never by a service binary) wherever the TLS leg matters. The optional `RATATOSKR__PUBLIC_CAPTURE__EXTRA_CA_FILE` is how the real client trusts such a CA.

`ratatoskr-x-bookmarks` refuses to start (exit code 78) without the limits, prices and OAuth keys of [`live-bookmark-source`](docs/specs/live-bookmark-source.md). Never run it against X from a test or to check a change: each page costs money. Its tests serve the X API from `wiremock`.

The operator listener defaults to `127.0.0.1:9087` (host only). Port `8080` is the Edge public API. `deploy/systemd/x.conf.example` is the operator example for all of the above; `services/x/tests/bootstrap.rs` loads it, so keep it in step with `x_core::config`.

`services/x/tests/smoke.rs::readiness_follows_the_relay` and `services/x/tests/bus_identity.rs` start their own authorization-enabled brokers from the shipped stanza `deploy/nats/identity.conf` (the service connects under the inbox prefix `_INBOX_x`), so `nats-server` must be on `PATH` (CI copies it out of the NATS container it starts; locally, install it or put the binary from `nats:2.15.4-alpine` on `PATH`). A missing binary fails the test.

The command list above and the `gate` job's `run:` steps are one list by rule; a step in `.github/workflows/ci.yml` diffs them and fails on drift, treating this document as the wrong side.

For a change to documents only, `git diff --check` is enough. `.github/workflows/fleet.yml` checks the
fleet invariants on every change.

## Workflow

1. Confirm documented provider capability, scope, rate/credit cost, and read/write consent.
2. Keep post, bookmark, folder membership, and local Ratatoskr collection semantics separate.
3. Name timestamps as observations unless the provider supplies authoritative save time.
4. Never infer removal from a partial page scan.
5. Test pagination, interruption, redelivery, rate limits, compliance state, and write idempotency.

Default CI uses synthetic fixtures and never personal X credentials.

## After you clone

Turn on the pre-commit hook, which refuses a private key or a credential in a URL. Git cannot turn it on
for you, so each clone does it once:

```bash
git config core.hooksPath .githooks
```

## The Rust skills in this repository

`.agents/skills/` holds eighteen Rust skills vendored from `po4yka/rust-skills`, and
`.claude/skills/` symlinks to them. Unlike the steps above this needs nothing from your machine: the
files are in the tree, so a fresh clone already has them.

Update them with the catalogue and never by hand:

```bash
npx skills update
```

That rewrites `.agents/skills/` and `skills-lock.json` from the catalogue. Run it in one repository,
read the diff, then apply the same change to every Ratatoskr repository whose stack is Rust.
`ratatoskr-workspace/.github/workflows/drift.yml` fails when one copy differs from the others.
