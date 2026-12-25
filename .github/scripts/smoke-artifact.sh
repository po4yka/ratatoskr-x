#!/usr/bin/env bash
# Runs both binaries of the built image once, as `deploy/systemd/` starts them.
#
# All containers share the network of the database container. That network is internal: it has no
# route out, so no step can reach X, and every address is 127.0.0.1 as in the units.
#
# usage: smoke-artifact.sh IMAGE COMMIT
set -euo pipefail

image=${1:?name the image}
commit=${2:?name the commit the image was built from}
name=x-smoke
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/$name.XXXXXX")

cleanup() {
  docker rm -f "$name-service" "$name-nats" "$name-db" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  rm -rf -- "${work:?}"
}
trap cleanup EXIT

fail() {
  echo "::error::$1" >&2
  docker logs --tail 40 "${2:-$name-db}" >&2 || true
  exit 1
}

# The answer to a GET on a loopback port. The image has no HTTP client, so bash speaks it.
get() {
  docker exec "$name-service" bash -c \
    "exec 3<>/dev/tcp/127.0.0.1/$1 && printf 'GET $2 HTTP/1.1\r\nHost: smoke\r\nConnection: close\r\n\r\n' >&3 && cat <&3" \
    2>/dev/null || true
}

# Runs the bookmark program and expects an exit status.
bookmarks() {
  local expected=$1 env=$2 code=0
  shift 2
  docker run --rm --network "container:$name-db" --env-file "$work/$env" "$image" \
    /usr/local/bin/ratatoskr-x-bookmarks "$@" || code=$?
  [ "$code" = "$expected" ] || fail "ratatoskr-x-bookmarks $* exited $code, expected $expected"
}

docker network create --internal "$name" >/dev/null
docker run -d --name "$name-db" --network "$name" \
  -e POSTGRES_USER=x -e POSTGRES_PASSWORD=x -e POSTGRES_DB=x \
  -e POSTGRES_INITDB_ARGS="--locale-provider=icu --icu-locale=und-x-icu --encoding=UTF8" \
  postgres:17@sha256:00bac32e99d4924150fa2a55aa5ae7ef0cea493b04f9484af55219ca20152a57 >/dev/null
docker run -d --name "$name-nats" --network "container:$name-db" \
  nats:2.15.4-alpine@sha256:fa092d225d8f01cf6a2e8dd0cb51f2dc9457a4cabc47996c18eb1c0bd79aa523 -js >/dev/null
for _ in $(seq 1 60); do
  if docker exec "$name-db" pg_isready -h 127.0.0.1 -U x -d x >/dev/null 2>&1; then break; fi
  sleep 1
done

# The service is ready only with the streams and durables that Edge provisions, so this creates them
# as Edge does.
docker run --rm -i --network "container:$name-db" -e NATS_URL=nats://127.0.0.1:4222 \
  natsio/nats-box:0.20.2@sha256:5162fca0f56ebe6f78e612e1ded143ce978e088393476033020e6251358dba6f \
  sh -eu >/dev/null <<'SH'
nats stream add ratatoskr_commands --subjects 'cmd.>' --defaults
nats stream add ratatoskr_events --subjects 'evt.>' --defaults
consumer() { nats consumer add "$1" "$2" --filter "$3" --pull --ack explicit --wait 30s --defaults; }
consumer ratatoskr_commands ratatoskr_x_browser_capture cmd.x.capture.requested.v1
consumer ratatoskr_events ratatoskr_x_extractor_reports evt.platform.operation.reported.v1
consumer ratatoskr_events ratatoskr_x_deletion_acks evt.knowledge.deletion.acknowledged.v1
SH

# The service signs in with a seed. This broker has no accounts, so any new one will do. The user of
# the image has to read it.
docker run --rm natsio/nats-box:0.20.2@sha256:5162fca0f56ebe6f78e612e1ded143ce978e088393476033020e6251358dba6f \
  nk -gen user > "$work/x.nkey"
chmod 755 "$work"
chmod 644 "$work/x.nkey"

# The shipped example. Only the database differs.
grep '^RATATOSKR__' deploy/systemd/x.conf.example \
  | sed 's#^\(RATATOSKR__DATABASE__URL\)=.*#\1=postgres://x:x@127.0.0.1:5432/x#' > "$work/service.env"
# What the owner adds for the bookmarks, with synthetic values.
{
  cat "$work/service.env"
  cat <<'ENV'
RATATOSKR__OAUTH__CLIENT_ID=synthetic
RATATOSKR__OAUTH__CLIENT_SECRET=synthetic
RATATOSKR__OAUTH__REDIRECT_URI=http://127.0.0.1:8917/callback
RATATOSKR__SECURITY__TOKEN_ENCRYPTION_KEY=Ly8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8
RATATOSKR__LIVE_BOOKMARKS__DAILY_POST_LIMIT=500
RATATOSKR__LIVE_BOOKMARKS__DAILY_COST_LIMIT_MICROUSD=2000000
RATATOSKR__LIVE_BOOKMARKS__POST_PRICE_MICROUSD=1000
RATATOSKR__LIVE_BOOKMARKS__USER_PRICE_MICROUSD=10000
ENV
} > "$work/bookmarks.env"

docker run -d --name "$name-service" --network "container:$name-db" \
  --env-file "$work/service.env" --volume "$work/x.nkey:/etc/ratatoskr/x.nkey:ro" "$image" >/dev/null
for _ in $(seq 1 60); do
  ready=$(get 9087 /health/ready)
  if grep -qF 'HTTP/1.1 200' <<<"$ready"; then break; fi
  sleep 1
done
grep -qF 'HTTP/1.1 200' <<<"$ready" || fail "not ready within 60 s: $ready" "$name-service"
grep -qF "$commit" <<<"$(get 9087 /version)" \
  || fail 'the service does not report the commit it was built from' "$name-service"
grep -qF 'posts.read' <<<"$(get 8094 /v1/capabilities)" \
  || fail 'the product listener does not name its capabilities' "$name-service"

bookmarks 78 service.env sync
bookmarks 77 bookmarks.env sync

docker stop -t 30 "$name-service" >/dev/null
code=$(docker inspect -f '{{.State.ExitCode}}' "$name-service")
[ "$code" = 0 ] || fail "the service exited $code after SIGTERM" "$name-service"
echo 'Service: ready, reports its commit, clean stop. Bookmarks: refuses missing keys and a missing account.'
