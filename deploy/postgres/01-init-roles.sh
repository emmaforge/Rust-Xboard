#!/bin/sh
set -eu

# Initializes non-superuser database roles on fresh PostgreSQL bootstrap:
#   - POSTGRES_MIGRATOR_USER (default: xboard_migrator): schema owner for startup migrations only.
#   - POSTGRES_APP_USER      (default: xboard_app):      least-privilege runtime DML role (no DDL, no superuser).
# Also enables pgvector when the image ships it: CREATE EXTENSION needs the superuser, which the
# migrator role is not, so later migrations can use the `vector` type without elevated privileges.

MIGRATOR_USER="${POSTGRES_MIGRATOR_USER:-xboard_migrator}"
MIGRATOR_PASSWORD="${POSTGRES_MIGRATOR_PASSWORD:-${POSTGRES_PASSWORD}}"
APP_USER="${POSTGRES_APP_USER:-xboard_app}"
APP_PASSWORD="${POSTGRES_APP_PASSWORD:-${POSTGRES_PASSWORD}}"

psql -v ON_ERROR_STOP=1 \
     --username "$POSTGRES_USER" \
     --dbname "$POSTGRES_DB" \
     -v migrator_user="$MIGRATOR_USER" \
     -v migrator_password="$MIGRATOR_PASSWORD" \
     -v app_user="$APP_USER" \
     -v app_password="$APP_PASSWORD" \
     -v target_db="$POSTGRES_DB" <<'EOSQL'
SELECT 'CREATE EXTENSION IF NOT EXISTS vector'
WHERE EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector') \gexec

SELECT format(
    'CREATE ROLE %I LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION PASSWORD %L',
    :'migrator_user', :'migrator_password'
)
WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'migrator_user') \gexec

SELECT format(
    'CREATE ROLE %I LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION PASSWORD %L',
    :'app_user', :'app_password'
)
WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'app_user') \gexec

SELECT format('REVOKE CREATE ON SCHEMA public FROM PUBLIC') \gexec
SELECT format('ALTER DATABASE %I OWNER TO %I', :'target_db', :'migrator_user') \gexec
SELECT format('ALTER SCHEMA public OWNER TO %I', :'migrator_user') \gexec

SELECT format('GRANT CONNECT ON DATABASE %I TO %I', :'target_db', :'app_user') \gexec
SELECT format('GRANT USAGE ON SCHEMA public TO %I', :'app_user') \gexec
SELECT format('GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO %I', :'app_user') \gexec
SELECT format('GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO %I', :'app_user') \gexec

SELECT format(
    'ALTER DEFAULT PRIVILEGES FOR ROLE %I IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO %I',
    :'migrator_user', :'app_user'
) \gexec
SELECT format(
    'ALTER DEFAULT PRIVILEGES FOR ROLE %I IN SCHEMA public GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO %I',
    :'migrator_user', :'app_user'
) \gexec
EOSQL
