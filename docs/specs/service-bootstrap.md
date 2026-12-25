# Service bootstrap

How the `ratatoskr-x` process reads its configuration, starts, reports its state to an operator, connects
to the shared database and broker, and stops.

## Configuration

- All configuration comes from environment variables with the prefix `RATATOSKR__`; `__` separates the
  levels. The set of keys is typed and closed: an unknown key under the prefix is an error that names the
  key and shows no secret value.
- Every key has a default or is optional, so an empty environment loads. One rejection reports all
  violations together. A value that is wrong for a secret key is never printed.
- No key of X is needed to start. Without the public-capture bearer token the service asks X nothing, see
  [explicit-capture](explicit-capture.md).

| Key after `RATATOSKR__` | Default and rule |
|---|---|
| `ADMIN__LISTEN_ADDR` | `127.0.0.1:9087`; any socket address is accepted |
| `API__LISTEN_ADDR` | `127.0.0.1:8094`; loopback only, see [read-routes](read-routes.md) |
| `DATABASE__URL`, `DATABASE__MAX_CONNECTIONS` | the PostgreSQL URL; 5 connections |
| `TELEMETRY__LOG_FORMAT`, `TELEMETRY__LOG_FILTER` | `json` (or `pretty`); `info` |
| `SECURITY__TOKEN_ENCRYPTION_KEY` | optional; base64url of exactly 32 bytes |
| `OAUTH__*` | see [oauth-connection](oauth-connection.md) |
| `BUDGETS__REQUEST_CAP_PER_WINDOW`, `BUDGETS__WINDOW_SECONDS` | 1000; 900, see [api-budget](api-budget.md) |
| `BUS__URL`, `BUS__NKEY_SEED_PATH` | `nats://` or `tls://`; an absolute path |
| `PUBLIC_CAPTURE__*` | see [explicit-capture](explicit-capture.md) |
| `TOMBSTONE__*` | see [removal-acknowledgement](removal-acknowledgement.md) |

## Exit codes

- 78: the configuration was rejected, or a configured public-capture bearer token file is absent, empty or
  unreadable, or it comes without a price or a daily limit that admits one read, or the extra CA file is
  unreadable. No network listener was bound, no HTTP endpoint was served, and the reason is on standard error.
- 1: any other start or runtime failure: telemetry, database, resolver or listener, or work that did not end
  within the shutdown window.
- The broker is never a reason to exit, and neither is the NKey seed file or a background task that stops.
- Each failure is a typed error whose type names the subsystem. No failure site builds an error from a
  free-form string.

## Telemetry

- Log events go to standard output, as one JSON object per event with the message and the level, or as
  pretty text.
- A filter expression that does not parse stops the start with a typed telemetry error, before any traffic.

## Operator routes

All four answers carry `Cache-Control: no-store`.

| Route | Answer |
|---|---|
| `GET /health/live` | 200 with `state: live` while the process runs |
| `GET /health/ready` | 200 with `state: ready`, or 503 with `state: not_ready`; `checks` lists each check with `name`, `ready` and, when it fails, `reason` |
| `GET /metrics` | Prometheus text, `text/plain; version=0.0.4; charset=utf-8` |
| `GET /version` | service `ratatoskr-x`, crate version, `git_sha` (`unknown` when not stamped) and the declared Rust version of the crate |

- The first check is `lifecycle`, with the reason `starting` or `draining`. The others are the components of
  [outbox-relay](outbox-relay.md). Their reasons are `starting`, `disconnected`, `restarting`, `stopped`,
  `publish_failed` and `message_overdue`. The service is ready when all of them are.
- No check probes the database. `outbox_upkeep` uses it every second and fails when it does not answer.

## Start and stop

- The service binds the operator and the product listener and serves both whether or not the broker answers. It tries to connect until it
  succeeds, after 1 second at first and at most 30 seconds, and reads the NKey seed file for each attempt.
- On SIGTERM or SIGINT readiness fails at once. The listeners and the tasks get 15 seconds to finish, longer than one
  call to the X API takes. The process then exits with 0, or with 1 when something was still running. The broker
  delivers an unfinished message again.

## Bus identity

- One function opens the NATS connection. It sets the inbox prefix `_INBOX_x`, because the broker lets
  this identity subscribe only to `_INBOX_x.>`. A connection without the prefix gets no JetStream reply.
- `deploy/nats/identity.conf` holds the X entry of the deployed ACL. Under that entry alone, the three
  durables verify and a publish of `evt.platform.operation.reported.v1` is acknowledged.
- The service consumes `ratatoskr_x_browser_capture`, `ratatoskr_x_extractor_reports` and
  `ratatoskr_x_deletion_acks`. Edge creates them. The service compares each one with its specification and never
  creates or changes one.

## Shared database

- The service uses the shared database `ratatoskr` on port 5432 as the role `ratatoskr_x`, and creates
  its own schema `x_archive` there.
- `deploy/postgres/role.sql` creates the role without superuser rights and grants it `connect, create` on
  `ratatoskr`. It holds no password.

## Operator example

`deploy/systemd/x.conf.example` ships with the repository, and the configuration loader accepts it. It sets
the operator address `127.0.0.1:9087`, the product address `127.0.0.1:8094`, the database URL above, the bus URL, the NKey seed path, the API
base URL `https://api.x.com`, 5 attempts, batch size 8 and a 2 second poll. The bearer-token path, the prices and the
daily limits are in it as comments.

Tests: `services/x/tests/bootstrap.rs`, `services/x/tests/smoke.rs`, `services/x/tests/bus_identity.rs`, `crates/x-core/tests/config.rs`,
`crates/x-http/tests/admin.rs`, `crates/x-telemetry/tests/telemetry.rs`.
