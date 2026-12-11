#!/usr/bin/env bash
# A local stack for working on the dashboard and the public site: Postgres in
# Docker, the relay, the dashboard twice (as a self-hosted install on :18081
# and as the hosted site runs on :18082), a fake model server and three
# workers.
#
#   scripts/ux/stack.sh up        build, then everything from nothing: the
#                                 database, the stack, an account, an API key,
#                                 the workers and a little traffic
#   scripts/ux/stack.sh down      stop everything and remove the database
#   scripts/ux/stack.sh status
#   scripts/ux/stack.sh start|stop|restart [db|relay|dash|hosted|backend|workers|all]
#
# After a change to a template: cargo build -p modelrelay-cloud, then
# `stack.sh restart dash` and `stack.sh restart hosted`.
#
# Everything listens on 127.0.0.1 only, and every credential here is a
# throwaway that exists only in this stack.
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
BIN=${CARGO_TARGET_DIR:-$ROOT/target}/debug
RUN=${UX_RUN_DIR:-$HERE/run}
PG_NAME=modelrelay-uxdev-pg
PG_PASSWORD=uxdev-local-only
PG=postgres://modelrelay:$PG_PASSWORD@127.0.0.1:55432
SECRET=uxdev-internal-secret
# A real key exported in your shell must not reach these processes.
unset MODELRELAY_API_KEY

start_one() { # name, then env and command
  local name=$1; shift
  if [ -f "$RUN/$name.pid" ] && kill -0 "$(cat "$RUN/$name.pid")" 2>/dev/null; then return; fi
  mkdir -p "$RUN"
  setsid nohup env "$@" >"$RUN/$name.log" 2>&1 &
  echo $! >"$RUN/$name.pid"
}
stop_one() {
  local name=$1
  if [ -f "$RUN/$name.pid" ]; then
    kill "$(cat "$RUN/$name.pid")" 2>/dev/null
    for _ in 1 2 3 4 5 6 7 8 9 10; do kill -0 "$(cat "$RUN/$name.pid")" 2>/dev/null || break; sleep 0.2; done
    kill -9 "$(cat "$RUN/$name.pid")" 2>/dev/null
    rm -f "$RUN/$name.pid"
  fi
}
answers() { # url: wait up to 30 s for it to answer
  for _ in $(seq 1 60); do curl -fsS -o /dev/null -m 2 "$1" 2>/dev/null && return 0; sleep 0.5; done
  echo "nothing answered at $1 (see $RUN/*.log)" >&2; return 1
}
start_db() {
  if docker inspect "$PG_NAME" >/dev/null 2>&1; then
    docker start "$PG_NAME" >/dev/null
  else
    docker run -d --name "$PG_NAME" -e POSTGRES_USER=modelrelay -e POSTGRES_PASSWORD=$PG_PASSWORD \
      -e POSTGRES_DB=modelrelay_relay -p 127.0.0.1:55432:5432 postgres:17 >/dev/null || return 1
  fi
  # Over TCP, so the server that only sets the database up does not count.
  for _ in $(seq 1 60); do
    docker exec "$PG_NAME" pg_isready -q -h 127.0.0.1 -U modelrelay -d modelrelay_relay 2>/dev/null && break
    sleep 0.5
  done
  docker exec "$PG_NAME" psql -h 127.0.0.1 -U modelrelay -d modelrelay_relay -tAc \
    "SELECT 1 FROM pg_database WHERE datname = 'modelrelay_dashboard'" | grep -q 1 \
    || docker exec "$PG_NAME" createdb -h 127.0.0.1 -U modelrelay modelrelay_dashboard
}
start() {
  case $1 in
    db) start_db ;;
    relay) start_one relay LISTEN_ADDR=127.0.0.1:18080 DATABASE_URL=$PG/modelrelay_relay \
        MODELRELAY_INTERNAL_SECRET=$SECRET MODELRELAY_PUBLIC_URL=http://127.0.0.1:18080 \
        MODELRELAY_SECRETS_KEY=uxdev-secrets "$BIN/modelrelay-server" ;;
    dash) start_one dash DATABASE_URL=$PG/modelrelay_dashboard MODELRELAY_RELAY_URL=http://127.0.0.1:18080 \
        MODELRELAY_INTERNAL_SECRET=$SECRET PUBLIC_RELAY_URL=http://127.0.0.1:18080 \
        PUBLIC_SITE_URL=http://127.0.0.1:18081 PORT=18081 "$BIN/modelrelay-cloud" ;;
    hosted) start_one hosted DATABASE_URL=$PG/modelrelay_dashboard MODELRELAY_RELAY_URL=http://127.0.0.1:18080 \
        MODELRELAY_INTERNAL_SECRET=$SECRET PORT=18082 "$BIN/modelrelay-cloud" ;;
    backend) start_one backend python3 "$HERE/fake_backend.py" 18090 ;;
    workers)
      [ -f "$RUN/api_key" ] || { echo "no API key yet: run bootstrap.js, or stack.sh up" >&2; return 1; }
      local key; key=$(cat "$RUN/api_key")
      start_one worker1 "$BIN/modelrelay-worker" --proxy-url http://127.0.0.1:18080 --api-key "$key" \
        --backend-url http://127.0.0.1:18090 --models "qwen3-coder-30b,llama3.3:70b" --worker-name tower-4090 --max-concurrency 4
      start_one worker2 "$BIN/modelrelay-worker" --proxy-url http://127.0.0.1:18080 --api-key "$key" \
        --backend-url http://127.0.0.1:18090 --models "qwen3-coder-30b,gemma-3-27b" --worker-name mac-studio --max-concurrency 2
      start_one worker3 "$BIN/modelrelay-worker" --proxy-url http://127.0.0.1:18080 --api-key "$key" \
        --backend-url http://127.0.0.1:18090 --models "llama3.3:70b" --worker-name rack-a6000 --max-concurrency 8 ;;
    all) start db && start relay && answers http://127.0.0.1:18080/health && start dash && start hosted && start backend \
        && { [ ! -f "$RUN/api_key" ] || start workers; } ;;
    *) echo "start what? db, relay, dash, hosted, backend, workers or all" >&2; return 1 ;;
  esac
}
stop() {
  case $1 in
    db) docker stop "$PG_NAME" >/dev/null 2>&1 ;;
    workers) stop_one worker1; stop_one worker2; stop_one worker3 ;;
    all) stop workers; stop_one backend; stop_one hosted; stop_one dash; stop_one relay; stop db ;;
    *) stop_one "$1" ;;
  esac
}
up() {
  (cd "$ROOT" && cargo build -p modelrelay-server -p modelrelay-worker -p modelrelay-cloud) || return 1
  start all || return 1
  answers http://127.0.0.1:18081/health && answers http://localhost:18082/health || return 1
  if [ ! -f "$RUN/api_key" ]; then (cd "$HERE" && node bootstrap.js) || return 1; fi
  start workers || return 1
  sleep 2
  (cd "$HERE" && node traffic.js)
  echo "dashboard  http://127.0.0.1:18081   (sign in as the account in lib.js)"
  echo "site       http://localhost:18082"
}
down() {
  stop all
  docker rm -f -v "$PG_NAME" >/dev/null 2>&1
  # The session and the key belonged to the database that is now gone.
  rm -f "$RUN"/auth.json "$RUN"/api_key "$RUN"/*.log "$RUN"/*.pid 2>/dev/null
  rmdir "$RUN" 2>/dev/null
  return 0
}
status() {
  local name
  for name in relay dash hosted backend worker1 worker2 worker3; do
    if [ -f "$RUN/$name.pid" ] && kill -0 "$(cat "$RUN/$name.pid")" 2>/dev/null; then echo "$name  running"; else echo "$name  stopped"; fi
  done
  local db; db=$(docker inspect -f '{{.State.Status}}' "$PG_NAME" 2>/dev/null) || db=none
  echo "db  $db"
}
cmd=${1:-up}; what=${2:-all}
case $cmd in
  up) up ;;
  down) down ;;
  status) status ;;
  start) start "$what" ;;
  stop) stop "$what" ;;
  restart) stop "$what"; start "$what" ;;
  *) echo "usage: stack.sh up|down|status|start|stop|restart [db|relay|dash|hosted|backend|workers|all]" >&2; exit 2 ;;
esac
