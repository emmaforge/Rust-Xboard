#!/usr/bin/env bash
# CI and Release share disposable databases. Never use an inherited database URL.
set -euo pipefail
umask 077
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if command -v pg_ctl >/dev/null; then
  pg_bin=$(dirname -- "$(command -v pg_ctl)")
else
  pg_bin=$(pg_config --bindir)
fi
for tool in initdb pg_ctl psql; do
  if [[ ! -x "$pg_bin/$tool" ]]; then
    printf 'Required PostgreSQL tool missing: %s/%s\n' "$pg_bin" "$tool" >&2
    exit 1
  fi
done
for tool in redis-server redis-cli cargo; do
  if ! command -v "$tool" >/dev/null; then
    printf 'Required test tool missing: %s\n' "$tool" >&2
    exit 1
  fi
done

# Short, private Unix socket paths avoid port collisions and TCP listeners.
scratch=$(mktemp -d /tmp/xboard-rust-tests.XXXXXXXX)
redis_pid=''
cleanup() {
  local status=$?
  trap - EXIT
  if (( status != 0 )); then
    for log in "$scratch/postgres.log" "$scratch/redis.log"; do
      if [[ -f $log ]]; then tail -n 30 -- "$log" >&2 || true; fi
    done
  fi
  if [[ -n $redis_pid ]]; then
    kill "$redis_pid" 2>/dev/null || true
    wait "$redis_pid" 2>/dev/null || true
  fi
  if [[ -f "$scratch/pg/postmaster.pid" ]] &&
     ! "$pg_bin/pg_ctl" -D "$scratch/pg" -m fast -w -t 30 stop; then
    printf 'Could not stop disposable PostgreSQL; retaining %s\n' "$scratch" >&2
    exit 1
  fi
  rm -rf -- "$scratch" || status=1
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

unset DATABASE_URL REDIS_URL PGHOSTADDR PGSERVICE REDISCLI_AUTH
export TEST_DATABASE_URL="postgresql://xboard_test@localhost/postgres?host=$scratch&port=5432"
export TEST_DATABASE_DESTRUCTIVE=1
export TEST_REDIS_URL="redis+unix://$scratch/redis.sock"

"$pg_bin/initdb" -D "$scratch/pg" --locale=C -E UTF8 -U xboard_test --auth=trust
"$pg_bin/pg_ctl" -D "$scratch/pg" -l "$scratch/postgres.log" \
  -o "-h '' -k $scratch -p 5432 -c max_connections=160" -w -t 30 start
[[ $("$pg_bin/psql" -XwAt "$TEST_DATABASE_URL" -c 'SELECT inet_server_addr() IS NULL') == t ]]

redis-server --port 0 --unixsocket "$scratch/redis.sock" --unixsocketperm 700 \
  --dir "$scratch" --save '' --appendonly no > "$scratch/redis.log" 2>&1 &
redis_pid=$!
redis_ready=false
for (( attempt = 0; attempt < 60; ++attempt )); do
  if [[ -S "$scratch/redis.sock" ]] &&
     [[ $(timeout 1 redis-cli -s "$scratch/redis.sock" ping 2>/dev/null) == PONG ]]; then
    redis_ready=true
    break
  fi
  kill -0 "$redis_pid" 2>/dev/null || break
  sleep 0.1
done
if [[ $redis_ready != true ]]; then
  printf 'Disposable Redis did not respond on its Unix socket\n' >&2
  exit 1
fi

cargo test --workspace --locked
cargo test --locked -p xboard-core --lib ops_cli::tests::v2_bundle_dir_loads_real_exporter_output -- --ignored --exact
