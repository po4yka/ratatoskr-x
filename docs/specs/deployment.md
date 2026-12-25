# Deployment

Which files of this repository the host installs, what has to exist before the first start, and what the published
artifact holds. The host itself is described in `ratatoskr-workspace`:
[host-provisioning](https://github.com/po4yka/ratatoskr-workspace/blob/main/docs/specs/host-provisioning.md) and
[release-artifacts](https://github.com/po4yka/ratatoskr-workspace/blob/main/docs/specs/release-artifacts.md).

## Artifact

- CI publishes `ghcr.io/po4yka/ratatoskr-x:sha-<commit>` for each commit on `main`, after the gate and a smoke test on
  `linux/arm64`. It holds `ratatoskr-x`, `ratatoskr-x-bookmarks`, `SHA256SUMS` and an SPDX SBOM.
- The `export` stage of the `Dockerfile` holds exactly the programs that an `ExecStart=` names.
- The smoke test starts the service with the shipped example and the durables of Edge, waits for readiness, compares the
  commit in `/version`, stops it with SIGTERM and expects 0. The bookmark program has to refuse missing keys with 78 and
  a missing account with 77. The containers have no route out, so nothing calls X.

## Units

| | `ratatoskr-x.service` | `ratatoskr-x-bookmarks.service` and `.timer` |
|---|---|---|
| Program | `/usr/local/bin/ratatoskr-x` | `/usr/local/bin/ratatoskr-x-bookmarks sync` |
| Started by | `ratatoskr.target` | the timer alone, see [the schedule](live-bookmark-source.md#schedule) |
| User, group | `ratatoskr-x`, with the shared group `ratatoskr` | the same |
| Configuration | `/etc/ratatoskr/x.conf` | the same file, because both share the daily limits |
| Ports, loopback | 9087 operator, 8094 product | none |
| Ready | `GET /health/ready` on 9087 | exit status 0, 75 or 77 |
| Log | `/mnt/nvme/ratatoskr/logs/x.log` | `/mnt/nvme/ratatoskr/logs/x-bookmarks.log` |

- `deploy/sysusers.d/ratatoskr-x.conf` creates the user and its group.
- The service starts again after 10 seconds, except after 78, because a rejected configuration stays rejected. A stop
  gets 30 seconds, twice what the service gives its open work.
- The bookmark unit joins neither the boot nor `ratatoskr.target`: each run costs money.
- Neither unit may write a file other than its log.

## Before the first start

| Needed | Mode | Without it |
|---|---|---|
| role `ratatoskr_x` from `deploy/postgres/role.sql`, after Platform's `02-grants.sql`, with a password | | the service ends with 1 |
| `/etc/ratatoskr/x.conf` from `deploy/systemd/x.conf.example`, with that password | `root:ratatoskr-x 0640` | the unit does not start |
| `/etc/ratatoskr/x.nkey`, and its public key in the broker's X entry | readable by `ratatoskr-x` | the unit does not start |
| the streams and the three durables that Edge creates | | the service runs and is not ready |

No key of X is needed for this. Then a captured text is saved, and a captured link is saved without a text.

## What the owner adds

- `/etc/ratatoskr/x-public-capture.token` with the prices and daily limits, for the text of captured links:
  [explicit-capture](explicit-capture.md#configuration).
- The client id and secret of the X app, the encryption key, the prices and the daily limits, for bookmarks:
  [live-bookmark-source](live-bookmark-source.md#what-the-owner-sets-up). A lost encryption key makes the stored tokens
  unreadable, and the account has to be connected again.
- The connection, by hand:

```bash
sudo systemd-run --pty --uid=ratatoskr-x --property=EnvironmentFile=/etc/ratatoskr/x.conf \
  /usr/local/bin/ratatoskr-x-bookmarks connect <user-uuid>
sudo systemctl enable --now ratatoskr-x-bookmarks.timer
```

Tests: `services/x/tests/deploy_files.rs`, `services/x/tests/bootstrap.rs`, `.github/scripts/smoke-artifact.sh`.
