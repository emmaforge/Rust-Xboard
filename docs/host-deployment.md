# Host Deployment — bare metal / systemd

**Status:** 2026-12-08, branch `fork/workstream-1`, HEAD `c11d933`.
**User decision 2026-12-11: this fork ships host/source deployment
only. Docker deployment is not provided or supported.** Systemd is the
supervisor on host (`Restart=always`).

**What this guide is:** install, run, upgrade, and recover the panel from
source on a plain Linux host — no container. Every path, port, env var,
and command below is grounded in the code or files cited. Values that
were briefed before `deploy/host/` landed are confirmed against those
files in the box below.

## Values — confirmed against `deploy/host/` (landed while this guide was being written)

Worker A created `deploy/host/` (unit, host `install.sh`, env template,
Caddyfile/nginx examples, Postgres+Redis notes, polkit rules) and Worker B
landed the updater's systemd-path code + tests while this guide was
being drafted. The guide was first written against the briefed values
and has since been **diffed against the landed files** — the briefed
values all match:

| Value | Confirmed in |
|---|---|
| Install root `/opt/xboard-rust`, binaries `/opt/xboard-rust/bin` | `deploy/host/xboard-api.service`, `deploy/host/env.example`, `deploy/host/install.sh` |
| systemd unit `xboard-api` | unit file; updater default `UPDATE_SYSTEMD_UNIT=xboard-api` (`crates/api/src/bin/update_apply.rs:253`) |
| Pidfile `/run/xboard-rust/xboard-api.pid` | unit (`RuntimeDirectory=xboard-rust` + the `ExecStart` assignment) and `env.example` |
| `UPDATE_RESTART_STRATEGY=systemd` | the unit's `ExecStart` assignment and `env.example` |
| `UPDATE_DIR=/opt/xboard-rust/data/updates` | `env.example`; also the new code default when unset (see §4) |
| Service user `xboard` | unit `User=xboard`; `install.sh` creates it |
| Reverse-proxy examples | `deploy/host/Caddyfile`, `deploy/host/nginx.conf` (note: **nginx.conf**, not `nginx-xboard.conf`) |
| `systemctl` permission | shipped polkit rule `deploy/host/polkit-49-xboard-api-restart.rules` (polkit ≥ 0.106); older polkit has no unit-scoped form and `install.sh` refuses the broad `.pkla` grant (M45) |
| Install script | `sudo bash deploy/host/install.sh [--dir /opt/xboard-rust] [--email …]` — see §5.2 |

Remaining non-load-bearing examples (operator's choice, nothing breaks):
the build checkout path `/usr/local/src/xboard-rust` in this guide, and
the Debian/Ubuntu package commands (Worker A's files also cover RHEL /
Fedora service names — see `deploy/host/NOTES-postgres-redis.md`).

## 1. Prerequisites

### 1.1 Host

- A Linux host with systemd (Debian 12/13 or Ubuntu 24.04 are the
  reference; any distro that can provide PostgreSQL 18 (pgvector optional)
  and Redis 7 works, but the package commands below are Debian/Ubuntu).
- Root (or sudo) for package install, user/unit setup, and the first
  install. Day-to-day the panel runs as the dedicated `xboard` user, not
  root.
- Outbound network for the first build (crates.io, pnpm registry) and,
  for self-update, to `api.github.com` / `github.com` (release downloads).
  A build done once can be repeated offline with `--locked` /
  `--frozen-lockfile` only if the caches are already populated.

### 1.2 Toolchain versions — from the repo, not guessed

`rust-toolchain.toml` pins the Rust version used for repository builds.
Use rustup and run Cargo from the checkout so it selects that version.
The table also lists the installer checks and host service versions.

| Tool | Version | Evidence |
|---|---|---|
| Rust | Version in `rust-toolchain.toml` | Install via rustup. `deploy/host/install.sh` checks Cargo ≥ 1.85 for edition 2024. The build uses the repository pin when Cargo runs through rustup. |
| Node.js | Stable 22.x from 22.13.0, or stable 23.5.0 and later | The installer checks the range required by both frontends, including their locked WASI fallback packages. `.nvmrc` pins 22.14.0. |
| pnpm | ≥ 12.10.0 | The installer uses `npm install -g pnpm@12.10.0` when pnpm is missing and npm is present. |
| Build tools | `cmake`, `pkg-config` | Install with the host package manager, e.g. `apt-get install -y --no-install-recommends cmake pkg-config` |
| PostgreSQL | **18** (17 also works); pgvector **optional** | `deploy/host/NOTES-postgres-redis.md` §1 — 18 is the target, 17 works, pgvector optional (no migration uses the `vector` type) |
| Redis | 7+ (optional) | Host package/service; `REDIS_URL` is empty by default (`deploy/host/env.example`) |
| PostgreSQL client | `pg_dump` / `pg_restore` (18) | Load-bearing for self-update: the updater fails closed when `pg_dump` is missing (`docs/self-update.md` §2); `postgresql-client-18` from PGDG |

On Debian/Ubuntu, PostgreSQL 18 is **not** in the distro repos (bookworm
ships 15, Ubuntu 24.04 ships 16) — install it from PGDG
(`apt.postgresql.org`), which also provides `postgresql-18-pgvector` and
`postgresql-client-18`:

```bash
# PGDG repo (Debian/Ubuntu) — run once as root
sudo apt-get install -y postgresql-common
sudo /usr/share/postgresql-common/pgdg/apt.postgresql.org.sh
sudo apt-get update
sudo apt-get install -y postgresql-18 postgresql-client-18 redis-server
# Optional, only if you want the vector extension available:
sudo apt-get install -y postgresql-18-pgvector
```

Check what you got (copy-pasteable):

```bash
psql --version            # expect psql (PostgreSQL) 18.x
pg_dump --version         # expect pg_dump (PostgreSQL) 18.x
redis-server --version    # expect Redis server v=7.x
cargo --version; rustc --version   # run from the checkout and compare with rust-toolchain.toml
node --version            # expect a supported stable version (repository pin: v22.14.0)
pnpm --version            # expect 12.10.0 or later
```

If `pnpm` is not on `PATH` after `npm install -g pnpm@12.10.0`, add npm's
global bin dir to `PATH` (where it lands depends on the Node install;
`npm root -g` shows it).

### 1.3 What the panel is (for sizing)

One Rust binary (`xboard-api`) + two React SPAs served from disk
(`web-user/dist`, `web-admin/dist`), backed by PostgreSQL 18 (pgvector
extension enabled when available, see §3) and optionally Redis 7. The API listens on
one port (default **7001**, `APP_HOST`/`APP_PORT`) and serves the API,
both SPAs, and subscription links from that single port — the reverse
proxy in §7 is a plain pass-through, no path splitting.

## 2. Directory layout (host)

All paths are under the install root.

```
/opt/xboard-rust/                  # XBOARD_INSTALL_ROOT
├── bin/
│   ├── xboard-api                # API binary (XBOARD_BIN_DIR)
│   └── xboard-cli                # ops CLI: install, migrate, update
├── web-user/dist/                # user portal SPA (built by pnpm)
├── web-admin/dist/               # admin console SPA (built by pnpm)
├── migrations/                   # sqlx migrations, embedded in the binary AND
│                                 # kept on disk (the updater swaps this dir)
├── rules/                        # compile-time embedded; not swapped by updates
├── .env                          # EnvironmentFile for the unit; secrets live here, mode 600
├── credentials.txt               # admin password from install.sh (0600, root-only)
├── data/
│   ├── updates/                  # UPDATE_DIR: staged releases,
│   │   ├── <tag>/payload         #   state.json / apply.json / update.lock,
│   │   └── backup/<tag>/         #   PG backups + snapshots
│   └── themes/                   # THEMES_DIR: uploaded theme zips
└── deploy/host/                  # (in the repo checkout, not the install root)
    ├── xboard-api.service        # systemd unit
    ├── install.sh                # host install script
    ├── env.example               # env template
    ├── Caddyfile                 # reverse-proxy example
    ├── nginx.conf                # reverse-proxy example
    ├── NOTES-postgres-redis.md   # Postgres + Redis setup notes
    └── polkit-49-xboard-api-restart.rules   # systemctl permission for self-update

/run/xboard-rust/
└── xboard-api.pid                # XBOARD_PID_FILE;
                                  # created by the API on startup, removed on clean
                                  # shutdown (crates/api/src/main.rs:59-85).
                                  # The directory must exist before the API starts:
                                  # the unit provides it via RuntimeDirectory=
                                  # (see §6); the API only warns if it cannot
                                  # write the pidfile, it does not fail startup —
                                  # but the updater cannot restart an API whose
                                  # pidfile is missing.

/usr/local/src/xboard-rust/        # build checkout (example path only)
```

Everything the updater swaps is a plain file under
`/opt/xboard-rust` and stays swapped until the next update.

## 3. PostgreSQL 18 + pgvector + Redis on the host

### 3.1 Database and roles

Install PostgreSQL first. After `install.sh` generates the connection
files (or after you prepare them for a manual install), follow the
[PostgreSQL setup notes](../deploy/host/NOTES-postgres-redis.md#2-create-the-database-and-the-least-privilege-roles)
to create the database and verify both role credentials. Do this before
starting `xboard-api`.

| Role | Purpose | Privileges |
|---|---|---|
| `xboard_migrator` (default; `POSTGRES_MIGRATOR_USER`) | Schema owner — **startup migrations only** | Owns database + `public` schema; the migrator pool is opened only for migrations, then closed (`crates/core/src/lib.rs:82-96`) |
| `xboard_app` (default; `POSTGRES_APP_USER`) | Least-privilege **runtime** role — the `DATABASE_URL` user | `CONNECT`, `USAGE` on `public`, `SELECT/INSERT/UPDATE/DELETE` on all tables, `USAGE/SELECT/UPDATE` on sequences, plus matching default privileges for future tables. No DDL, no superuser |

The setup revokes public schema creation, grants the app role access to
objects created by the migrator, and enables the optional `vector`
extension when available. A retry leaves existing role passwords intact.

### 3.2 Redis (optional)

Redis is a read-cache only; the panel runs without it (`REDIS_URL` empty
by default, `deploy/host/env.example`). If you want it, install and start
the host Redis service (enable append-only persistence in its config if
you want cache persistence across restarts):

```bash
sudo systemctl enable --now redis-server   # Debian/Ubuntu package name
redis-cli ping                              # expect PONG
```

Then set `REDIS_URL=redis://127.0.0.1:6379/0` in §4. Redis Cluster
(`REDIS_NODES`) is also supported by the code but is out of scope for a
single-host install — leave `REDIS_NODES` empty.

## 4. Environment file

`deploy/host/install.sh` generates `/opt/xboard-rust/.env` from
`deploy/host/env.example` on first run (JWT_SECRET + DB passwords
generated, never printed) and keeps existing secrets on re-runs. If you
ever write the file by hand, copy `deploy/host/env.example` to
`/opt/xboard-rust/.env`, mode `600`, owned by the service user, and
generate secrets first — never reuse the example placeholders:

```bash
openssl rand -hex 24   # PostgreSQL role passwords (per deploy/host/env.example)
openssl rand -hex 32   # JWT_SECRET — REQUIRED: at least 32 high-entropy
                       # bytes; startup refuses empty, <32-byte, low-entropy,
                       # or placeholder secrets (deploy/host/env.example)
```

Minimum host `.env` (values in `<…>` are yours; everything else is
literal — this is what `deploy/host/env.example` carries). The updater
variables at the end are called out in the table below:

```dotenv
APP_HOST=127.0.0.1
APP_PORT=7001

# Runtime DB role (least privilege) + migrator role (DDL, startup only)
DATABASE_URL=postgresql://xboard_app:<app-password>@127.0.0.1:5432/xboard
# MIGRATION_DATABASE_URL lives in migration.env (0600), not here (M60)
RUN_MIGRATIONS=false
DATABASE_MAX_CONNECTIONS=32
DATABASE_MIN_CONNECTIONS=4

# Empty = no Redis (default). Set to redis://127.0.0.1:6379/0 to enable.
REDIS_URL=
REDIS_NODES=
REDIS_NAMESPACE=

JWT_SECRET=<64-hex-chars-from-openssl-rand--hex-32>
JWT_TTL_SECONDS=604800

# Reverse proxy (see §7): the proxy's IP/CIDR. Unset = loopback only
# (`127.0.0.0/8`, `::1/128` — the code default since R-M1, so a
# same-host Caddy/Nginx works with no entry here); explicitly empty
# disables all trust, and X-Forwarded-For / X-Real-IP are then ignored
# (crates/core/src/config.rs:108).
# R3-M1: when Cloudflare sits in front of the proxy, ALSO append its
# published edge ranges here (https://www.cloudflare.com/ips/) — the
# API's TCP peer is the local proxy, never an edge node, so the
# X-Forwarded-For walk only skips the edge hop (Cloudflare writes the
# real client IP, the proxy appends the edge IP) when the ranges are in
# THIS list. Without them, every Cloudflare user is attributed to one
# edge IP and per-IP rate limiting becomes per-edge-IP limiting.
TRUSTED_PROXIES=127.0.0.1/32
# Cloudflare edge ranges trusted for `CF-Connecting-IP` ONLY (R2-M1),
# and ONLY when the API directly faces Cloudflare with NO reverse
# proxy in front (the TCP peer itself is an edge node — the ranges must
# then ALSO be in `TRUSTED_PROXIES`, because the API ignores all
# headers from a peer outside it). In the standard host deployment the
# peer is the local proxy, so this variable can never match: leave it
# empty, keep the proxy's `CF-Connecting-IP` strip (§7), and put the
# edge ranges in `TRUSTED_PROXIES` above. Filling only this variable
# (the pre-R3-M1 docs' advice) does nothing in this topology.
CLOUDFLARE_TRUSTED_PROXIES=
CORS_ALLOWED_ORIGINS=
MAX_CONCURRENT_REQUESTS=1024

# Dist / theme paths — absolute on host. The code defaults are relative
# (./web-user/dist, ./web-admin/dist, ./data/themes — config.rs:153-157)
# and only resolve if the process CWD is the install root, so pin them.
WEB_USER_DIST=/opt/xboard-rust/web-user/dist
WEB_ADMIN_DIST=/opt/xboard-rust/web-admin/dist
THEMES_DIR=/opt/xboard-rust/data/themes

RUST_LOG=info,xboard_core=info,xboard_api=info

# ---- Self-update (host) — all five are load-bearing, see §8 ----
XBOARD_INSTALL_ROOT=/opt/xboard-rust
XBOARD_BIN_DIR=/opt/xboard-rust/bin
XBOARD_PID_FILE=/run/xboard-rust/xboard-api.pid
UPDATE_DIR=/opt/xboard-rust/data/updates
UPDATE_RESTART_STRATEGY=systemd
UPDATE_SYSTEMD_UNIT=xboard-api
# UPDATE_REPO=<owner/repo>            # fork repo that publishes releases; unset = "not configured"
# UPDATE_SIGNING_PUBLIC_KEY=<64-hex>  # override requires UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1
# UPDATE_ALLOW_PRERELEASE=0
# UPDATE_GITHUB_TOKEN=                # optional, avoids unauthenticated rate limits
# UPDATE_HEALTH_TIMEOUT_SECS=120
```

For a manual install, also create `/opt/xboard-rust/migration.env` with
mode 0600 and owner `xboard:xboard` (§5.2). Add this setting and do not
reuse the app password. If you use a Unix socket or a different database
host, adjust both connection files to match.

```dotenv
MIGRATION_DATABASE_URL=postgresql://xboard_migrator:<migrator-password>@127.0.0.1:5432/xboard
```

Why each updater variable is set on host — and which defaults are
already host-safe (Worker B, uncommitted at the time of writing):

| Variable | Code default if unset | Why it is set anyway |
|---|---|---|
| `XBOARD_PID_FILE` | `<XBOARD_INSTALL_ROOT>/run/xboard-api.pid` when an install root is set, else `/app/run/xboard-api.pid` (`crates/api/src/main.rs:59-85`, `update_apply.rs:234-239`) | `ExecStart` sets the path under the unit's runtime directory after systemd loads `.env` |
| `UPDATE_DIR` | `<XBOARD_INSTALL_ROOT>/data/updates` when an install root is set, else `/app/data/updates` (`crates/core/src/services/update.rs:443-461`) — the legacy `/app/...` default applies only when no install root is given and is unsupported | Set explicitly in `env.example` so the location is visible, not implicit |
| `UPDATE_RESTART_STRATEGY` | Auto-detection cannot identify a systemd host reliably | The API unit sets `systemd` in `ExecStart`. Keep the same value in `.env` for CLI updates launched from a shell. The `direct` strategy bypasses systemd and can start a second API on the same port |
| `XBOARD_INSTALL_ROOT` | parent of the running CLI binary's dir (`update_apply.rs:212-221`) | Correct on host when the CLI lives in `/opt/xboard-rust/bin` — set explicitly so the value is pinned, not derived |
| `UPDATE_SYSTEMD_UNIT` | `xboard-api` (`update_apply.rs:253`) | Set explicitly in `ExecStart` and `env.example` so both entry points select the same unit |

## 5. Build from source + install

### 5.1 Build

From the repo checkout (example path `/usr/local/src/xboard-rust`).
`deploy/host/install.sh` runs this build itself (see §5.2). It checks
Cargo, Node.js and pnpm (see §1.2) and requires `openssl`. The commands
below are the manual equivalent:

```bash
cd /usr/local/src/xboard-rust

# Rust binaries — the command used by deploy/host/install.sh
cargo build --release --locked --package xboard-api --bin xboard-api --bin xboard-cli
ls -l target/release/xboard-api target/release/xboard-cli

# Frontend — the commands used by deploy/host/install.sh, per SPA
cd web-user && pnpm install --frozen-lockfile && pnpm run gen:api && pnpm build && cd ..
cd web-admin && pnpm install --frozen-lockfile && pnpm run gen:api && pnpm build && cd ..
ls -l web-user/dist/index.html web-admin/dist/index.html
```

Notes:

- `pnpm run gen:api` regenerates the typed API client from the repo-root
  `openapi.json` (`web-user/package.json:8`, `web-admin/package.json:8`).
  It needs no running server — it reads the committed file.
- First build downloads crates + pnpm packages (network required).
  `--locked` / `--frozen-lockfile` fail the build rather than silently
  resolving newer versions.
- Build time on a small VPS is minutes for Rust release mode; the
  `target/` dir is large (gigabytes) — it stays in the checkout, it is
  never installed.

### 5.2 Install

**Preferred: Worker A's script** (`deploy/host/install.sh`). From the
repo checkout, as root (usage per the script header):

```bash
cd /usr/local/src/xboard-rust
sudo bash deploy/host/install.sh [--dir /opt/xboard-rust] [--email admin@example.com]
```

The script is idempotent and safe to re-run for upgrades. It checks
the build tools (see §5.1), creates the `xboard` user and the
`/opt/xboard-rust` layout, builds the backend and both
frontends, copies binaries / dists / `migrations/` / `rules/` into place,
generates `/opt/xboard-rust/.env` from `deploy/host/env.example` on first
run (secrets generated, never printed), installs + enables the unit and
the polkit rule, and restarts the service if it is already active. It
does **NOT** install PostgreSQL/Redis, create the database/roles (§3),
configure the reverse proxy (§7), or create the first admin (§5.3) — on
a fresh install it prints the exact `xboard-cli install` command
instead; `--email`/`--password`/`--secure-path`/`--server-token` are
only used on a re-run when the service is already running. The generated
admin password is saved to `/opt/xboard-rust/credentials.txt` (0600,
root-only).

**Manual fallback for a fresh install only.** Keep any existing `.env`
and `migration.env` when repairing or upgrading a deployment.

```bash
# Service user (same one install.sh creates)
sudo useradd --system --home-dir /opt/xboard-rust --shell /usr/sbin/nologin xboard

sudo mkdir -p /opt/xboard-rust/bin /opt/xboard-rust/web-user /opt/xboard-rust/web-admin \
             /opt/xboard-rust/data/updates /opt/xboard-rust/data/themes
sudo cp /usr/local/src/xboard-rust/target/release/xboard-api \
        /usr/local/src/xboard-rust/target/release/xboard-cli \
        /opt/xboard-rust/bin/
sudo cp -r /usr/local/src/xboard-rust/web-user/dist /opt/xboard-rust/web-user/dist
sudo cp -r /usr/local/src/xboard-rust/web-admin/dist /opt/xboard-rust/web-admin/dist
sudo cp -r /usr/local/src/xboard-rust/migrations /opt/xboard-rust/migrations
sudo cp -r /usr/local/src/xboard-rust/rules /opt/xboard-rust/rules
sudo chown -R xboard:xboard /opt/xboard-rust
sudo chmod 755 /opt/xboard-rust/bin/xboard-api /opt/xboard-rust/bin/xboard-cli
sudo install -m 0600 -o xboard -g xboard \
  /usr/local/src/xboard-rust/deploy/host/env.example /opt/xboard-rust/.env
sudo install -m 0600 -o xboard -g xboard /dev/null /opt/xboard-rust/migration.env
```

Edit both files as described in §4 before following the database setup
in §3.1. Generate separate role passwords and enter each one only in
the matching connection URL and at its PostgreSQL setup prompt.

The updater swaps `bin/xboard-api`, `bin/xboard-cli`, `web-user/dist`,
`web-admin/dist`, `migrations/` (`SWAP_ENTRIES`,
`update_apply.rs:1072-1079`) — so the service user must own all five
paths, and `pg_dump`/`pg_restore` must be on that user's `PATH`
(`postgresql-client-18` installs them system-wide, so this is normally
already true).

### 5.3 First run — `xboard-cli install`

Prepare the database roles and both environment files first (§3 and §4).
`migration.env` supplies the schema owner to `xboard-migrate.service`.
On a manual install, install the units in §6 before starting the API.
Keep the API on loopback. Start it and check health before initializing
the administrator, as the fresh installer instructs. The API unit starts
the migration unit and waits for it to succeed.

```bash
sudo systemctl start xboard-api &&
  curl -fsS --max-time 10 http://127.0.0.1:7001/api/v1/health
```

If the API is still starting, wait briefly and repeat the health check.
Proceed only after HTTP 200 with `"database":"ok"`. Run the installer’s
printed command in an interactive terminal as the service user, from
the installation root where `.env` is located. Substitute your
administrator email address.

```bash
cd /opt/xboard-rust
sudo -u xboard ./bin/xboard-cli install --email admin@example.com
```

- Omit `--password` / `--server-token` to auto-generate them. **Generated
  secrets print ONLY on an interactive terminal** — never to piped or
  logged stdout (R-L24). Run this command in a real terminal and save
  the output when it appears.
- Save the generated administrator password, hidden admin path and node
  token securely before configuring the public proxy (§7). An installer
  rerun against an active, healthy service can also initialize the
  account and may write `credentials.txt` with mode 0600, owned by root.
  Remove that file after saving the credentials and confirming login.

## 6. systemd unit — install, enable, start

Use the repository's [API unit](../deploy/host/xboard-api.service) and
[migration unit](../deploy/host/xboard-migrate.service). `install.sh`
installs both and rewrites `/opt/xboard-rust` when `--dir` specifies
another install root. The API waits for the migration unit to succeed.

Settings to keep when adapting the templates:

- `WorkingDirectory=/opt/xboard-rust` — the relative defaults for the
  dist/theme paths (`./web-user/dist`, `./data/themes`) and dotenv's
  `.env` lookup all resolve against the CWD. §4 pins absolute paths
  anyway; the working directory is the backstop.
- `RuntimeDirectory=xboard-rust` — creates `/run/xboard-rust` owned by
  the service user at start. Without it the API cannot write its
  pidfile there (it only warns and continues — `main.rs:123-136` — but
  the updater then cannot find the process to restart).
- `Restart=always` — this is the host supervisor. There is **no
  entrypoint supervisor on host**.
- `ExecStart` sets the update strategy, update unit, pidfile, tool search
  path and migration settings after systemd loads `.env`. `env.example`
  also supplies the update variables for `xboard-cli` when run from a shell.
- `KillMode=process` — load-bearing for self-update (re-audit H-HOST-1):
  the detached updater is spawned via `setsid` (new session, same
  cgroup); systemd's default `KillMode=control-group` would SIGTERM the
  updater on every `systemctl stop`/`restart`, killing the apply at the
  restart step. Only the main process is signalled with `process`.
- `TimeoutStopSec=30` — bounds how long systemd waits for the API to exit
  after SIGTERM before SIGKILLing it; `systemctl stop` blocks for up to
  this long. (It is not in sync with the updater's `wait_pid_gone(30s)` —
  the systemd stop/restart arms never call it; that wait is direct-mode
  only.)
- `After=postgresql.service` only orders startup (no `Requires`), so a
  host that runs Postgres externally, or under a differently-named unit,
  still works. Redis is optional: uncomment the `After=redis-server.service`
  line if Redis runs on this host (Debian/Ubuntu name;
  RHEL/Fedora use `redis.service`).
- `ProtectSystem=strict` keeps the system read-only. `ReadWritePaths`
  includes the install root because the detached updater must rename
  directories within it. This makes the install tree, including `.env`,
  writable by the trusted service user.
- No `PIDFile=` directive is required: systemd tracks the main process
  itself (`Type=simple`); the pidfile under `/run` exists for the
  *updater*, not for systemd.

For a manual install at `/opt/xboard-rust`, prepare the database roles
and both environment files before starting the API. See §6.2 for the
required polkit rule when using self-update.

```bash
cd /usr/local/src/xboard-rust
sudo install -m 0644 deploy/host/xboard-api.service deploy/host/xboard-migrate.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now xboard-api
sudo systemctl status xboard-api --no-pager
```

### 6.1 First-run checklist — migrations run on startup (verified, not assumed)

**Migrations run in the `xboard-migrate.service` oneshot, not in the
API process (M60).** The migrator credential lives only in
`/opt/xboard-rust/migration.env` (0600); `xboard-api.service` has
`Requires/After xboard-migrate.service` and `RUN_MIGRATIONS=false`, so the
long-running API never holds DDL credentials. (A bare binary run without
the units still defaults `RUN_MIGRATIONS` to true for dev convenience.)
After the first start:

```bash
# 1. Service is up and the health endpoint answers with the DB reachable
curl -fsS --max-time 10 http://127.0.0.1:7001/api/v1/health
# expect: HTTP 200 with "database":"ok" in the body — the endpoint runs
# SELECT 1 (crates/api/src/lib.rs:75-98) and answers 503 when the DB is
# unreachable. (The body is an ApiEnvelope around HealthStatus; check the
# database field, not the exact envelope shape.)

# 2. Migrations actually applied
sudo -u postgres psql -d xboard -c "SELECT version FROM _sqlx_migrations ORDER BY version;"

# 3. No startup errors in the journal
sudo journalctl -u xboard-api -n 100 --no-pager

# 4. Open the panel: https://<your-domain>/  (user portal)
#    Admin console: https://<your-domain>/<secure_path>/  (default secure_path
#    is "admin" until xboard-cli install sets one; spa.rs:404-409)
#    Log in with the admin account from §5.3, then set app_url in
#    Admin → Settings to the public panel URL — several flows fail closed
#    without it (magic-link Origin fallback was removed, F-08). Checkout
#    specifically needs either `app_url` or an https request through a
#    trusted proxy: with no `app_url`, the panel derives the gateway
#    `notify_url`/`return_url` from the request Host only when the peer is
#    trusted and `X-Forwarded-Proto` says https (R-M1). A same-host
#    Caddy/Nginx is trusted by default (loopback, `127.0.0.0/8` + `::1`),
#    so a TLS-terminating same-host proxy needs no extra config — but a
#    plain-http staging panel has no trusted https Host, so `app_url`
#    (e.g. `http://<staging-ip>:18080`) must be set there or every
#    checkout fails with a 400. The API logs a startup warning while
#    `app_url` is unset.
```

`RUN_MIGRATIONS` controls migrations when starting the API binary
directly. The systemd deployment always runs the migration unit first.
For a direct deployment with startup migrations disabled, run migrations
separately before serving the new version.

### 6.2 `systemctl` permission — the updater must be able to restart its own service

The detached updater restarts the API by shelling out to plain
`systemctl restart xboard-api` (and `systemctl stop xboard-api` before a
PG restore) — `update_apply.rs:1727-1740` (stop) and `:1782-1794`
(restart). It does **not** use `sudo`, so the user the updater runs as
(the service user, when the update is triggered from the admin UI) must
be authorised to manage the `xboard-api` unit, or every self-update
fails at the restart step with `systemctl restart xboard-api failed`.
That authorisation is shipped, not improvised: `install.sh` installs
the polkit rule from the repo — `deploy/host/
polkit-49-xboard-api-restart.rules` for polkit ≥ 0.106 (Debian 13,
Ubuntu 24.04+, Fedora) into `/etc/polkit-1/rules.d/
49-xboard-api-restart.rules` (picked up automatically, no daemon reload),
For older polkit (< 0.106) `.rules` files are ignored and the `.pkla`
form cannot scope by unit/verb, so `install.sh` **refuses** to install
a broad manage-units grant (M45): upgrade polkit, or self-update
restart stays denied (fail-closed). The rule grants the `xboard` user
`start`, `stop`, `restart` and `reset-failed` on `xboard-api.service`,
and `start` and `reset-failed` on `xboard-migrate.service` only. What the
staging checklist (`docs/self-update.md` §7) still
has to prove on a real host is that the rule as installed actually lets
the admin-UI-triggered apply restart the service.

Keep the API and updater under the unprivileged `xboard` account and
use the shipped polkit rule. The updater calls `systemctl` directly and
does not invoke a sudo wrapper.

## 7. Reverse proxy — Caddy and nginx

The panel listens on one port (7001 by default) and serves the API
(`/api/*`), the user portal (`/`), the admin console
(`/{secure_path}/`, default `/admin`), theme assets (`/theme/…`), and
subscription links (`/{subscribe_path}/{token}`, default `/s/{token}`)
from it (`crates/api/src/spa.rs:386-390`). The proxy is therefore a
straight pass-through — no path routing. Point the proxy at
`127.0.0.1:7001` and set `APP_HOST=127.0.0.1` in §4 so the panel is not
directly reachable.

Use one of the templates linked below. Replace the example hostname and
match the upstream port to `APP_PORT`. Keep the full request path intact,
including the configured admin and subscription paths. The templates
support node WebSockets on `/ws` and `/api/v2/server/ws` and give uploads
roughly 17 MB at the proxy. The app still enforces its own size limits.

### 7.1 Caddy

Copy or import the [Caddyfile](../deploy/host/Caddyfile) into your Caddy
configuration and set your hostname. The template uses automatic HTTPS.
Arrange DNS and certificate challenge access for that hostname, and make
the site log directory writable by Caddy and private to operators. Keep
the site filters that drop the URI, `Authorization`, `Cookie` and
`Referer`. A separate global access log can bypass those filters.

```bash
sudo caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile \
  && sudo systemctl reload caddy
curl -fsS https://panel.example.com/api/v1/health
```

### 7.2 nginx

Install the [nginx template](../deploy/host/nginx.conf) once in nginx’s
`http` context. On Debian or Ubuntu, put it in `sites-available` and
enable it from `sites-enabled`. On RHEL, use the standard `conf.d`
include. Set `ssl_certificate` and `ssl_certificate_key` to your issued
certificate and key before validation. HTTP on port 80 only redirects
to HTTPS. The template uses `http2 on;` (nginx 1.25.1 or newer with the
HTTP/2 module). On an older build with that module, use its supported
`listen 443 ssl http2;` syntax and remove the separate `http2` directive.

Keep `xboard_safe` for HTTPS access logs and keep redirect logs disabled.
The nginx error log can include request paths on upstream errors. Keep
that file restricted to root, preserve the permission after rotation,
and leave the log level at `warn` or higher.

```bash
sudo nginx -t && sudo systemctl reload nginx
curl -fsS http://127.0.0.1:7001/api/v1/health
curl -fsS https://panel.example.com/api/v1/health
```

### 7.3 Forwarded client IP and operator checks

- With a proxy on another host, bind the API to a private interface and
  restrict access to the proxy. List its IP or CIDR in `TRUSTED_PROXIES`
  (§4) so rate limiting and audit logs can use the forwarded client IP.
- With Cloudflare in front of the proxy, include its published edge ranges
  in `TRUSTED_PROXIES` along with the immediate proxy. Configure Caddy to
  trust forwarded headers only from those upstream edge ranges if you
  use Caddy in this topology. Keep the template’s `CF-Connecting-IP`
  strip in place. `CLOUDFLARE_TRUSTED_PROXIES` applies to a direct API
  connection from Cloudflare.
- After TLS health succeeds, check client-IP attribution, one normal node
  WebSocket connection and a subscription fetch with an assigned test
  token. Confirm that the proxy access log omits request paths and
  credential headers. Keep the verification output private.

## 8. Upgrade flow

### 8.1 Self-update via the admin UI / CLI (normal path)

Self-update engine (`docs/self-update.md`), with the systemd
strategy. Trigger from Admin → Updates, or from the host:

```bash
cd /opt/xboard-rust   # so dotenv loads .env (xboard-cli.rs:315)
sudo -u xboard ./bin/xboard-cli update check
sudo -u xboard ./bin/xboard-cli update download   # optional: stage first
sudo -u xboard ./bin/xboard-cli update apply
sudo -u xboard ./bin/xboard-cli update status
sudo -u xboard ./bin/xboard-cli update rollback [--restore-db]
```

What happens on host (see `docs/self-update.md` §5 for the full apply
sequence):

1. Lock, re-verify the staged bundle (SHA-256 + Ed25519), disk preflight.
2. **PG backup FIRST** (`pg_dump --format=custom` to
   `<UPDATE_DIR>/backup/<tag>-<timestamp>-<pid>/db-backup.dump`) — fails closed without a
   backup. Needs `pg_dump` on the service user's `PATH`.
3. Snapshot binaries + `.env` + `.version` + `migrations/` with a hash
   manifest.
4. Atomic swap of the five entries in §5.2. On host all five targets are
   plain paths under `/opt/xboard-rust`, usually one filesystem, so the
   rename fast path applies; the copy-then-rename `EXDEV` fallback stays
   available in code.
5. `.version` marker written under `bin/` — on host there is no
   entrypoint to read it; the marker is maintained by the updater itself
   (written after the swap, restored on rollback) and is a harmless extra
   file in the host `bin/` directory, plus a rollback input.
6. Stop the API, then run migrations with the new binary
   (`xboard-cli __run-migrations`).
7. Restart via `systemctl restart xboard-api` (§6.2 permission applies),
   then the health check requires three consecutive HTTP 200 responses
   reporting the new version from `http://127.0.0.1:7001/api/v1/health`,
   with a 120 s default timeout. If it fails, the updater attempts rollback,
   restarts the previous version and checks its health.
8. Rollback: `update rollback` restores the snapshot; a second rollback
   with no intervening apply is refused (backups are consumed).
   `--restore-db` additionally runs `pg_restore` — only for migrations
   that are not backwards-compatible (policy: expand-then-contract,
   `docs/self-update.md` §5). When it runs, the updater stops the API
   first with `systemctl stop xboard-api`; there is **no**
   `api-paused` marker on host — the systemd path does not use that
   legacy supervisor marker (`pause_supervisor_for_restore` returns
   false for non-container strategies, `update_apply.rs:1664-1687`),
   because `systemctl stop`
   does not trigger a `Restart=always` relaunch.

Prerequisites before the first self-update (`docs/self-update.md`
§4/§7): the production Ed25519 public key is compiled in. Using a
different key via `.env` also requires `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1`.
Remaining operator steps:
confirm/set the private key as the GitHub secret `UPDATE_SIGNING_KEY`
before the first release, and set `UPDATE_REPO` to the fork's repo —
never upstream `huangming774/rust-xboard`, or the updater overwrites
fork changes. Until `UPDATE_REPO` is set, check reports "not
configured" and apply refuses.

### 8.2 Manual upgrade (rebuild + restart)

When self-update is not configured, or as the recovery path:

```bash
cd /usr/local/src/xboard-rust
git pull                                  # or copy the new tree in
cargo build --release --locked --package xboard-api --bin xboard-api --bin xboard-cli
cd web-user && pnpm install --frozen-lockfile && pnpm run gen:api && pnpm build && cd ..
cd web-admin && pnpm install --frozen-lockfile && pnpm run gen:api && pnpm build && cd ..

# Back up first (see §9), then stop, swap, start:
sudo systemctl stop xboard-api
sudo cp target/release/xboard-api target/release/xboard-cli /opt/xboard-rust/bin/
sudo cp -r web-user/dist/. /opt/xboard-rust/web-user/dist/
sudo cp -r web-admin/dist/. /opt/xboard-rust/web-admin/dist/
sudo cp -r migrations/. /opt/xboard-rust/migrations/
sudo chown -R xboard:xboard /opt/xboard-rust
sudo systemctl start xboard-api
curl -s http://127.0.0.1:7001/api/v1/health; echo
```

Migrations run on startup (§6.1), so no separate migration step is
needed — but if the release notes say a migration is not
backwards-compatible, do the manual upgrade inside a maintenance window
and keep the §9 backup until the new version is confirmed healthy.

## 9. Backup / rollback pointers

- **Scheduled backup (H13):** `deploy/host/xboard-backup.sh` +
  `.service`/`.timer` — daily `pg_dump` (custom format) into a 0700
  directory, 0600 dump and config archive, `pg_restore --list` check,
  SHA-256 sidecars for both files, and 14 complete sets retained by default.
  If a checksum file cannot be written, the job reports failure and the
  new set does not displace a complete backup. Older incomplete sets with
  missing, empty or non-regular checksum files age out after 24 hours.
  If no complete set is available, the newest aged pair is kept for
  manual recovery assessment until a complete set is available. A retained
  pair with missing checksums has unverified integrity. Verify both checksums
  before restoring. You can configure an off-site command
  (`BACKUP_OFFSITE_CMD`, e.g. rclone). Install commands are in the
  script header. The command receives the dump as `$1` and config archive
  as `$2`. For each checksum call, `$1` is the checksum file and `$2`
  is still the config archive. Use the restore steps below.
  Before switching from the old directory lock, pause the timer, stop
  starting manual backups, and let any old backup and its child processes
  finish. The new script refuses to start while `.backup.lock` exists, even
  if its recorded process has exited. Remove a leftover old lock only after
  verifying those processes have stopped. After switching, resume the timer
  and use the new script for manual backups. Keep `.backup.flock` in the
  backup directory so scheduled and manual runs always lock the same file.
- **Panel backup (before any upgrade or cutover):** `pg_dump` of the
  `xboard` database (custom format) + a copy of `/opt/xboard-rust/.env`
  and `migration.env`, plus a copy of `/opt/xboard-rust/data/`.
  On an existing install, `install.sh` also saves a separate 0600
  `data/backups/pre-upgrade-<timestamp>.dump` and checks its archive
  directory with `pg_restore --list` before proceeding.
  The self-update's own PG backup lives at
  `<UPDATE_DIR>/backup/<tag>-<timestamp>-<pid>/db-backup.dump` — it is a per-update safety
  net, not a substitute for a scheduled backup.
- **Self-update rollback:** `xboard-cli update rollback [--restore-db]`
  (§8.1, step 8). Old `backup/<tag>-<timestamp>-<pid>/` trees are pruned at the start of
  each apply, keeping the 3 most recent plus the one the current
  `apply.json` references.
- **Rollback vs applied migrations (round-5 U1 + round-6 V1):** the
  migrate oneshot deliberately has no `RemainAfterExit`, so every API
  start re-runs migrations first (an install.sh upgrade therefore
  really applies new migrations; a migration failure keeps the API
  down). Any rollback (install.sh, self-update automatic health-gate
  rollback, manual `update rollback`) restores binaries/dist only,
  never the DB by default: the old CLI then meets already-applied
  newer migrations and would refuse (unknown-applied, fail-closed)
  now and at reboot. The rollback therefore writes the single
  acceptance marker `data/migrate-allow-unknown.env`
  (`MIGRATION_ALLOW_UNKNOWN_APPLIED=1`; read DIRECTLY by the
  migration code since round 7, with the migrate unit's
  EnvironmentFile as a redundant channel -- a pure self-update
  chain never reinstalls /etc units) BEFORE restarting the old
  version, and
  records it in apply state / rollback output (`update status`
  shows whether it is present). The operator must then choose and
  record one of: restore the pre-upgrade dump and delete the
  marker, or keep the marker while running the old version.
  Forward roll removes it only when every applied migration is
  embedded in the target version (round-8 F8-P1-3): self-update
  apply verifies and clears; an intermediate version keeps the
  marker and status shows it. install.sh asks the new CLI to
  verify/clear after the health gate and reports the rechecked
  state. A successful `--restore-db` rollback also clears
  it. Acceptance is evaluated across every systemd source (main
  unit, drop-ins in /etc, /run, /usr/local/lib and /usr/lib,
  and the EnvironmentFile chain including migration.env/.env)
  with systemd last-wins/reset semantics; unreadable sources
  fail closed. install.sh deletes accepting legacy drop-ins in
  those .d dirs; a flag hand-written into the main unit or
  migration.env/.env is reported, not silently edited.
  "Rolled back and healthy" never means the DB was
  restored.
- **Single instance only (round-8 B8-P1-2):** run exactly one
  `xboard-api` process per database. A second instance is detected
  via a Postgres advisory lock and surfaces as a loud log warning +
  `multi_instance_detected` in Admin → Updates (not fail-closed, so
  rolling restarts are not bricked). Pure self-update machines
  must refresh `/etc/polkit-1/rules.d/49-xboard-api-restart.rules`
  from `deploy/host/` as root when the updater warns the rule is
  stale (pre-round-8 rules lack `reset-failed`).
- **Migration cutover rollback (traffic revert + manual replay):** the
  cutover runbook, `docs/migration-cutover.md` §"Rollback" — that
  procedure is about cutting traffic back to the PHP panel after a
  migration, not about self-update; do not confuse the two.
- **Full re-install:** the manual steps in §5.2 rebuild the tree from
  the checkout; the database is untouched by a reinstall, so a
  re-installed panel on the same DB comes back with the same data (and
  the same migrations, which are idempotent).

### Restore a scheduled backup

Practice with a disposable database and installation directory first.
Choose the matching dump and config archive from a trusted backup set.
In the backup directory, set `dump` and `config` to their filenames
with the same timestamp. Pause the backup timer and ensure no backup
is still running before changing the live files.

```bash
sha256sum --strict -c -- "${dump}.sha256" "${config}.sha256" &&
  pg_restore --list -- "$dump" >/dev/null &&
  tar -tvzf "$config"
```

Confirm both expected files report `OK`. Review all archive members.
Expect regular files and directories for `.env`, optional
`migration.env` and `data/migrate-allow-unknown.env`, and the
`data/themes` and `data/uploads` trees. Stop if a member is a link,
an absolute path, outside those paths, or has a `..` path component.
Review exclusions and files absent from the archive before deciding
what to keep from the current installation.

After these checks, stop the API and confirm it stopped successfully.
Use the migrator credentials and connection settings for the intended
database. For the default TCP setup:

```bash
systemctl stop xboard-api &&
  pg_restore --clean --if-exists --single-transaction --exit-on-error \
    --no-password -h 127.0.0.1 -U xboard_migrator -d xboard -- "$dump" &&
  tar --no-same-owner -xzf "$config" -C /opt/xboard-rust
```

If the chain fails, do not start the API. Check the failed step and
recover it before resuming. Restore `xboard:xboard` ownership on the
extracted files and directories before starting the API. Keep the
environment files and any migration acceptance marker at mode 0600.
Confirm the binary, migration state and acceptance marker match the
restored database, then run `systemctl reset-failed xboard-api xboard-migrate.service`
and `systemctl start xboard-api`. Verify the service and its health
endpoint before re-enabling scheduled backups.

## 10. Troubleshooting

Logs first — everything the panel writes goes to the journal (stdout /
stderr) and, for the updater, to the update log under `UPDATE_DIR`:

```bash
sudo systemctl status xboard-api --no-pager
sudo journalctl -u xboard-api -n 200 --no-pager
sudo journalctl -u xboard-api -f                    # follow live
sudo journalctl -u xboard-api --since "1 hour ago" --no-pager
ls -l /opt/xboard-rust/data/updates/               # state.json / apply.json / update.lock
cat /opt/xboard-rust/data/updates/state.json
```

| Symptom | Likely cause | Action |
|---|---|---|
| `systemctl start` fails immediately | Bad `.env` (missing `DATABASE_URL`, `JWT_SECRET` too short / placeholder) — startup refuses | `journalctl -u xboard-api -n 50`; fix `.env` (§4); `systemctl restart xboard-api` |
| Health endpoint 503 / `database: "unavailable"` | Postgres down, wrong role password, or `DATABASE_URL` host wrong | `systemctl status postgresql`; test the §3.1 `psql` connect commands; check `DATABASE_URL` |
| Health endpoint connection refused | API not listening (crashed on start, or port conflict) | `journalctl`; `ss -ltnp \| grep 7001` — something else on 7001 must move or `APP_PORT` must change |
| Admin/user portal 404 on `/` or `/admin` | `WEB_USER_DIST` / `WEB_ADMIN_DIST` wrong, or `WorkingDirectory` wrong so the relative defaults resolve elsewhere | Check the §4 absolute paths exist and contain `index.html`; `systemctl status` shows the working directory in the `CWD` line of `systemctl show xboard-api -p WorkingDirectory` |
| `update check` says "not configured" | `UPDATE_REPO` unset | Set it in `.env` to the fork's repo; `systemctl restart xboard-api` (the API reads env at start; the CLI reads `.env` from its CWD) |
| `update apply` fails: `systemctl restart xboard-api failed` | §6.2 — the service user cannot manage its own unit (polkit rule missing / wrong polkit version) | Check the installed rule (`/etc/polkit-1/rules.d/49-xboard-api-restart.rules`, polkit ≥ 0.106 required); re-run `install.sh` to reinstall it |
| `update apply` fails: `pg_dump` missing / failed | `postgresql-client-18` not installed, or DB unreachable from the service user | `sudo apt-get install -y postgresql-client-18`; test `pg_dump` as the `xboard` user |
| `update apply` restarts the wrong thing / two APIs on 7001 | `UPDATE_RESTART_STRATEGY` unset → auto-detect picked `direct` | Set `UPDATE_RESTART_STRATEGY=systemd` in `.env` (§4 table); kill the stray direct-spawned process, `systemctl restart xboard-api` |
| `update apply` fails: disk space | Not enough free space under `UPDATE_DIR` | Free space; old staged dirs (`<UPDATE_DIR>/<tag>`) and old backups (`<UPDATE_DIR>/backup/`) are safe to delete when no apply is in progress |
| `update status` disagrees with reality | Stale `state.json` vs settings mirror | On-disk files are the source of truth (`docs/self-update.md` §1); check `apply.json` + the journal, not just the admin UI |
| Panel serves but subscriptions 404 | `subscribe_path` / `app_url` misconfigured | Set `app_url` in Admin → Settings to the public URL; check the subscribe path setting |
| `xboard-cli` run from elsewhere ignores `.env` | dotenv loads `.env` from the CWD (`xboard-cli.rs:315`) | `cd /opt/xboard-rust` first, or export the variables explicitly |

## 11. What is UNVERIFIED (host)

> Snapshot dated 2026-12-29 (round-9): counts below are historical;
> staging has since run real installs/updates (see audit reports).
> Re-verify before relying on any number here.

- **`deploy/host/` has landed and this guide was diffed against it**
  (unit, install script, env template, proxy examples, Postgres/Redis
  notes, polkit rules — see the box at the top). Historical note:
  when this section was first written no host install had run and
  only static checks (`systemd-analyze verify`, `bash -n`) had been
  done in the sandbox; staging installs/updates have run since.
- **No real host, no real Postgres/Redis, no real systemd service** were
  touched while writing this guide. The sandbox has no
  `pg_dump`/`psql` — `systemctl` exists and systemd is PID 1 here,
  but no unit was created and no panel was started.
- **Self-update on host has never run end to end.** The systemd restart
  arms are covered by stub-`systemctl` unit tests in the tree
  (`rollback_under_systemd_restarts_via_systemctl_and_restores_version_marker`,
  `swap_plan_under_systemd_config_uses_the_host_layout`,
  `host_unit_env_resolves_to_host_layout`,
  `pg_dump_missing_error_tells_host_operators_to_install_the_client`,
  plus the re-audit's `shipped_systemd_unit_keeps_the_detached_updater_alive`
  and `shipped_systemd_unit_read_write_paths_cover_the_swap_set`).
  Stub tests prove argv only, not real systemd/polkit/cgroup
  behaviour. The `systemctl` permission model (§6.2) and the no-`api-paused`
  restore path are code-traced only. The staging checklist that proves
  them is `docs/self-update.md` §7.
- **Redis service name on Debian 13 is unverified** (re-audit L-HOST-13):
  `redis-server.service` is the Debian 12 name; confirm on the staging
  host whether Debian 13 still provides it (redis→valkey transition)
  before relying on the `After=` line.
- **Key ceremony complete, release path unverified** — the production
  public key is committed in source, but no `UPDATE_REPO` value is set
  on this host and no signed release exists yet; CI
  signing has never run on a runner.
- **First-release consequence (intended):** the first release fails at
  signing until the operator confirms/sets the `UPDATE_SIGNING_KEY`
  secret (the private key must live only in that secret and the
  operator's offline backup).

## 12. Files

- `deploy/host/xboard-api.service` — systemd unit.
- `deploy/host/install.sh` — host install script (also the upgrade path).
- `deploy/host/env.example` — env template.
- `deploy/host/Caddyfile`, `deploy/host/nginx.conf` — reverse-proxy examples.
- `deploy/host/NOTES-postgres-redis.md` — Postgres + Redis setup notes.
- `deploy/host/polkit-49-xboard-api-restart.rules` — polkit rule for the updater's `systemctl` calls.
- `deploy/host/xboard-migrate.service` — migration oneshot (M60).
- `deploy/host/xboard-backup.{sh,service,timer}` — scheduled verified backups (H13).
- `docs/self-update.md` — the updater runbook (§2 systemd strategy, §7 host staging checklist).
- `docs/migration-cutover.md` — cutover / rollback runbook (migration, not self-update).
- `deploy/host/env.example` — host env template.
