#!/usr/bin/env bash
# Run the staging seed (or clean it up) on the staging host.
#
#   bash run-seed.sh        # insert/refresh the seed data (idempotent)
#   bash run-seed.sh clean  # delete the seed data again
#
# The DB connection is read from /opt/xboard-rust/.env (DATABASE_URL) on
# this host. Credentials are never printed or stored anywhere by this script.
set -euo pipefail
cd "$(dirname "$0")"

MODE="${1:-seed}"
case "$MODE" in
  seed)  FILE="seed.sql" ;;
  clean) FILE="cleanup.sql" ;;
  *) echo "usage: $0 [seed|clean]" >&2; exit 2 ;;
esac

ENV_FILE="/opt/xboard-rust/.env"
URL="$(grep -E '^DATABASE_URL=' "$ENV_FILE" | head -n 1 | cut -d= -f2-)"
URL="${URL%%\?*}"          # strip any ?query
URL="${URL%$'\r'}"         # tolerate CRLF
if [ -z "$URL" ]; then
  echo "error: DATABASE_URL not found in $ENV_FILE" >&2
  exit 1
fi

rest="${URL#*://}"         # user:pass@host:port/db
auth="${rest%%@*}"
hostport_db="${rest#*@}"
db_user="${auth%%:*}"
db_pass="${auth#*:}"
[ "$db_pass" = "$auth" ] && db_pass=""
hostport="${hostport_db%%/*}"
db_name="${hostport_db#*/}"
db_host="${hostport%%:*}"
db_port="${hostport#*:}"
[ "$db_port" = "$hostport" ] && db_port=5432
if [ -z "$db_user" ] || [ -z "$db_name" ] || [ -z "$db_host" ]; then
  echo "error: could not parse DATABASE_URL" >&2
  exit 1
fi

PGPASSWORD="$db_pass" psql -h "$db_host" -p "$db_port" -U "$db_user" -d "$db_name" \
  -v ON_ERROR_STOP=1 -f "$FILE"
