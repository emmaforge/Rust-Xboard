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
umask 077
# M59 guardrails: fake users/orders into a real DB -- explicit confirm.
if [ "${SEED_CONFIRM:-}" != "staging" ]; then
  echo "refusing: set SEED_CONFIRM=staging to confirm this is NOT production" >&2
  exit 1
fi
case "$(hostname)" in
  *prod*) echo "refusing: hostname looks like production" >&2; exit 1 ;;
esac

MODE="${1:-seed}"
case "$MODE" in
  seed)  FILE="seed.sql" ;;
  clean) FILE="cleanup.sql" ;;
  *) echo "usage: $0 [seed|clean]" >&2; exit 2 ;;
esac

ENV_FILE="/opt/xboard-rust/.env"
# Parse with urllib: percent-encoded passwords, IPv6 hosts and
# quoted .env values all break naive shell splitting.
db_sslmode='' db_user='' db_pass='' db_host='' db_port='' db_name=''
# Keep the parser's exit status so an unreadable file stops before psql.
db_fields="$(python3 - "$ENV_FILE" <<'PYEOF'
import re, shlex, sys
from urllib.parse import urlparse, unquote, parse_qs
url = ""
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    m = re.match(r"\s*(?:export\s+)?DATABASE_URL\s*=\s*(.*?)\s*$", line)
    if m:
        # Last wins, matching install/backup .env semantics.
        url = m.group(1).strip().strip("'\"")
if not url:
    print("echo 'error: DATABASE_URL not found' >&2; exit 1"); sys.exit()
u = urlparse(url)
if u.scheme not in ("postgres", "postgresql"):
    print("echo 'error: unsupported DATABASE_URL scheme' >&2; exit 1"); sys.exit()
vals = {
    "db_sslmode": parse_qs(u.query).get("sslmode", [""])[0],
    "db_user": unquote(u.username or ""),
    "db_pass": unquote(u.password or ""),
    "db_host": u.hostname or "",
    "db_port": str(u.port or 5432),
    "db_name": unquote(u.path.lstrip("/")),
}
if not vals["db_user"] or not vals["db_host"] or not vals["db_name"]:
    print("echo 'error: could not parse DATABASE_URL' >&2; exit 1"); sys.exit()
for k, v in vals.items():
    print(f"{k}={shlex.quote(v)}")
PYEOF
)"
eval "$db_fields"
unset db_fields

# M59: refuse when app_url does not look like staging/test.
# Fail closed: a failed query or unset app_url must NOT read as
# "looks like staging".
if ! APP_URL="$(PGSSLMODE="${db_sslmode:-prefer}" PGPASSWORD="$db_pass" psql -h "$db_host" -p "$db_port" -U "$db_user" -d "$db_name" -tA -c "SELECT value FROM v2_settings WHERE name='app_url'" 2>/dev/null)"; then
  echo "refusing: could not read app_url from the database" >&2
  exit 1
fi
# Round-6 V6 (F6-12): exact host/label match -- a prod URL
# containing the substring "test" must not pass.
# Round-7 F7-P2-6: parse the HOST exactly -- substring matches let
# https://panel.example.com/x?y=staging.z and localhost.evil.com pass.
if ! APP_URL="$APP_URL" python3 - <<'PYEOF'
import os, sys
from urllib.parse import urlparse
host = (urlparse(os.environ["APP_URL"]).hostname or "").lower()
labels = host.split(".")
ok = (
    host in ("localhost", "127.0.0.1", "::1")
    or labels[0] in ("staging", "test")
    or "staging" in labels
)
sys.exit(0 if ok else 1)
PYEOF
then
  if [ "${SEED_ALLOW_PROD_LIKE:-}" != "1" ]; then
    echo "refusing: app_url host does not look like staging (SEED_ALLOW_PROD_LIKE=1 to override)" >&2
    exit 1
  fi
fi
if [ "$MODE" = "seed" ]; then
  python3 generate_seed.py >/dev/null
  echo "seed credentials written to seed-credentials.txt (0600)"
fi
PGSSLMODE="${db_sslmode:-prefer}" PGPASSWORD="$db_pass" psql -h "$db_host" -p "$db_port" -U "$db_user" -d "$db_name" \
  -v ON_ERROR_STOP=1 -f "$FILE"
