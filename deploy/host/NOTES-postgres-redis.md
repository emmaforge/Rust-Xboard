# Postgres + Redis — host setup notes (quoted by the host install guide)
#
# Run AFTER `deploy/host/install.sh` (which generates /opt/xboard-rust/.env
# with the passwords below) and BEFORE `systemctl start xboard-api`.
# All commands run on the panel host as root unless noted. No Docker is
# involved on this path.

## 1. Install PostgreSQL

PostgreSQL 18 is the target (same major as the Docker image
`pgvector/pgvector:pg18`); 17 works too. pgvector is OPTIONAL: no
migration in `migrations/` uses the `vector` type (verified 2026-12-08
by grep — zero matches), so a host without pgvector still runs. The
role-setup script below enables the extension only if the image ships
it (`CREATE EXTENSION ... WHERE EXISTS`), exactly like the Docker
first-boot path.

Debian / Ubuntu (PGDG repo — distro repos ship older majors):

```bash
apt-get install -y postgresql-18 postgresql-client-18
# Optional, only if you want the vector extension available:
apt-get install -y postgresql-18-pgvector
```

RHEL / Fedora (PGDG repo):

```bash
dnf install -y postgresql18-server postgresql18
/usr/bin/postgresql-18-setup initdb
systemctl enable --now postgresql-18
```

Make sure Postgres listens on loopback: `DATABASE_URL` in
`/opt/xboard-rust/.env` points at `127.0.0.1:5432`. The stock config
(`listen_addresses = 'localhost'`, port 5432) is fine. If your Postgres
only listens on a Unix socket, change `DATABASE_URL` /
`MIGRATION_DATABASE_URL` to use the socket dir instead, e.g.
`postgresql://xboard_app:PASSWORD@/xboard?host=/var/run/postgresql`.

`pg_dump` must be on PATH for the xboard user: the self-update preflight
fails CLOSED without it (docs/self-update.md §5 step 4). The
`postgresql-client` package above provides it; verify with
`command -v pg_dump`.

## 2. Create the database and the least-privilege roles

Roles (identical to `deploy/postgres/01-init-roles.sh`, the Docker
first-boot script — same role names, attributes, grants, default
privileges):

| Role | Purpose | Privileges |
|---|---|---|
| `xboard_migrator` | Schema owner; startup SQLx migrations only, then the connection is closed | Owns database + `public` schema; `LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION` |
| `xboard_app` | Runtime role for `DATABASE_URL` | `CONNECT`, `USAGE` on `public`, `SELECT/INSERT/UPDATE/DELETE` on all tables, `USAGE/SELECT/UPDATE` on all sequences + the same via `ALTER DEFAULT PRIVILEGES` for future objects. No DDL, no superuser. |
| `postgres` (superuser) | Bootstrap/maintenance only; never used by the API | — |

Preferred method — reuse the repo script (it is host-safe: it only needs
`psql` and the env vars below):

```bash
# Passwords come from the .env install.sh generated; the script reads
# POSTGRES_MIGRATOR_PASSWORD / POSTGRES_APP_PASSWORD from the environment
# (falling back to POSTGRES_PASSWORD) and POSTGRES_USER / POSTGRES_DB.
set -a; . /opt/xboard-rust/.env; set +a
export POSTGRES_USER=postgres POSTGRES_DB=xboard

# Idempotent: only create when the database does not exist yet, so the
# whole section is safe to re-run (a bare `createdb` errors when the
# database already exists).
sudo -u postgres psql -tAc "SELECT 1 FROM pg_database WHERE datname='xboard'" | grep -q 1 \
  || sudo -u postgres createdb xboard
sudo -u postgres -E bash deploy/postgres/01-init-roles.sh
```

(`-E` preserves the exported passwords into the postgres user's shell.
Run from the repo checkout, or copy `deploy/postgres/01-init-roles.sh`
to the host first. The script is idempotent — safe to re-run.)

Fallback — inline SQL, same statements (replace the three passwords with
the values from `/opt/xboard-rust/.env`):

```sql
-- As the postgres superuser:  sudo -u postgres psql -d xboard
-- pgvector is optional: enable it only when the extension is available
-- (a bare CREATE EXTENSION errors when pgvector is not installed).
SELECT 'CREATE EXTENSION IF NOT EXISTS vector'
WHERE EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector') \gexec

CREATE ROLE xboard_migrator LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE
  NOINHERIT NOREPLICATION PASSWORD '<MIGRATOR_PASSWORD>';
CREATE ROLE xboard_app LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE
  NOINHERIT NOREPLICATION PASSWORD '<APP_PASSWORD>';

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
ALTER DATABASE xboard OWNER TO xboard_migrator;
ALTER SCHEMA public OWNER TO xboard_migrator;

GRANT CONNECT ON DATABASE xboard TO xboard_app;
GRANT USAGE ON SCHEMA public TO xboard_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO xboard_app;
GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO xboard_app;
ALTER DEFAULT PRIVILEGES FOR ROLE xboard_migrator IN SCHEMA public
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO xboard_app;
ALTER DEFAULT PRIVILEGES FOR ROLE xboard_migrator IN SCHEMA public
  GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO xboard_app;
```

Note: if the roles already exist (re-run), the script form skips
creation; the inline form errors on the duplicate `CREATE ROLE` — use
`DO $$ BEGIN ... EXCEPTION WHEN duplicate_object THEN NULL; END $$`
or just re-run the script form instead.

## 3. Verify

```bash
# Runtime role can connect and read (empty tables before first boot):
PGPASSWORD="$(grep '^POSTGRES_APP_PASSWORD=' /opt/xboard-rust/.env | cut -d= -f2-)" \
  psql -h 127.0.0.1 -U xboard_app -d xboard -c 'SELECT 1;'
# Roles + ownership:
sudo -u postgres psql -d xboard -c '\du' -c '\dn+'
```

Then start the panel: `systemctl start xboard-api`, and check
`curl -fsS http://127.0.0.1:7001/api/v1/health` (the endpoint also runs
`SELECT 1`, so a 200 proves the app role reaches the DB).

## 4. Redis (optional — skip unless you need the read cache)

The panel runs PostgreSQL-only by default (`REDIS_URL` empty). To add a
local single node:

```bash
# Debian/Ubuntu:
apt-get install -y redis-server
systemctl enable --now redis-server   # service name: redis-server.service
# RHEL/Fedora:
dnf install -y redis
systemctl enable --now redis          # service name: redis.service
```

Then in `/opt/xboard-rust/.env`:

```
REDIS_URL=redis://127.0.0.1:6379/0
```

and enable **启用 Redis 缓存** live in Admin Settings — no restart
needed (the toggle is read at runtime). If you enable Redis, also
uncomment the matching `After=redis-server.service` (Debian) /
`After=redis.service` (RHEL) line in
`/etc/systemd/system/xboard-api.service` and run
`systemctl daemon-reload` so boot ordering is correct.

For Redis Cluster instead, set comma-separated `REDIS_NODES`
(`host:port,host:port`) — it takes precedence over `REDIS_URL`.
`REDIS_NAMESPACE` is an optional key prefix for shared Redis instances.

### Debian 13 note (verified 2026-12-08 on the staging host)

The `redis-server` package name is still correct on Debian 13
(trixie): `apt-cache policy` shows `redis-server 5:8.0.2-3` in
`trixie/main`, and the install above works as written (service name
`redis-server.service`, also aliased as `redis.service`). `valkey-server`
8.1.1 is in the same repo as an alternative — it speaks RESP, so the
panel's `redis` client connects to it unchanged; no code change is
needed either way. This closes the earlier open question about Debian 13
Redis/Valkey package naming.

On a small host (the staging box has 920 MB RAM), cap the cache so it
cannot eat the machine — append to `/etc/redis/redis.conf` (or
`/etc/valkey/valkey.conf`) and restart the service:

```
maxmemory 128mb
maxmemory-policy allkeys-lru
```

Default Debian config already binds loopback only (`127.0.0.1`, `::1`)
with no password, which is what a single-host panel wants; do not
expose port 6379 publicly.

Two-step enable — setting `REDIS_URL` alone is NOT enough: after a
restart the cache reports `configured: true` but `state: "disabled"`.
The runtime switch must also be flipped (Admin Settings → 启用 Redis
缓存, or `POST /api/v2/{secure_path}/system/redisCache`
`{"enabled": true, "cluster": false}` with the admin `auth_data` token);
the endpoint verifies connectivity first and only then persists the
switch. Check with `GET /api/v2/{secure_path}/system/redisCache`:
`state` is `"disabled"` (PostgreSQL-only), `"active"` (connected), or
`"fallback"` (enabled but unreachable — reads fall back to PostgreSQL).
Turning the switch back off returns the panel to PostgreSQL-only mode
without a restart.

Verify: `redis-cli ping` → `PONG`; after enabling the toggle, the admin
dashboard cache counters move (or watch the API log for Redis errors).
