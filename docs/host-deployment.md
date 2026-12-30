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
| Pidfile `/run/xboard-rust/xboard-api.pid` | unit (`RuntimeDirectory=xboard-rust` + `Environment="XBOARD_PID_FILE=…"`) and `env.example` |
| `UPDATE_RESTART_STRATEGY=systemd` | unit `Environment=` (wins over `EnvironmentFile`) and `env.example` |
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

There is **no `rust-toolchain.toml`** in the repo, so no Rust version is
pinned. The versions below are the host build requirements checked or
used by `deploy/host/install.sh` and the host notes:

| Tool | Version | Evidence |
|---|---|---|
| Rust | latest stable 1.x (floating), ≥ 1.85 | Install via rustup (`stable` channel); `deploy/host/install.sh` checks cargo ≥ 1.85 |
| Node.js | 22 (≥ 22) | `deploy/host/install.sh` checks node ≥ 22 |
| pnpm | 12 | `npm install -g pnpm@12`; the host installer can install it when npm is present |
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
cargo --version; rustc --version   # expect a 1.x stable pair
node --version            # expect v22.x
pnpm --version            # expect 12.x
```

If `pnpm` is not on `PATH` after `npm install -g pnpm@12`, add npm's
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

### 3.1 Roles — `deploy/postgres/01-init-roles.sh`

The repo already has the role setup as `deploy/postgres/01-init-roles.sh`.
It is plain `psql` and runs on the host, once, as the PostgreSQL
superuser, with the env vars from §4 exported. It creates, idempotently (`WHERE NOT EXISTS`):

| Role | Purpose | Privileges |
|---|---|---|
| `xboard_migrator` (default; `POSTGRES_MIGRATOR_USER`) | Schema owner — **startup migrations only** | Owns database + `public` schema; the migrator pool is opened only for migrations, then closed (`crates/core/src/lib.rs:82-96`) |
| `xboard_app` (default; `POSTGRES_APP_USER`) | Least-privilege **runtime** role — the `DATABASE_URL` user | `CONNECT`, `USAGE` on `public`, `SELECT/INSERT/UPDATE/DELETE` on all tables, `USAGE/SELECT/UPDATE` on sequences, plus matching default privileges for future tables. No DDL, no superuser |

It also enables the `vector` extension when the image/server ships it
(`CREATE EXTENSION IF NOT EXISTS vector`, superuser-only — which is why
it happens here, not in a migration), and revokes `CREATE ON SCHEMA
public FROM PUBLIC`.

**No current migration requires the `vector` type** (verified: no
`CREATE EXTENSION` and no `vector` column in `migrations/*.sql` at this
HEAD — `deploy/host/NOTES-postgres-redis.md` confirms the same by grep) —
so pgvector is **optional**: the extension is enabled now so a later
migration can use it without elevated privileges, and the script skips
the `CREATE EXTENSION` step silently when the server does not ship it
(`pg_available_extensions` guard). Install `postgresql-18-pgvector`
only if you want the extension available.

Run it once, as root, **after** `deploy/host/install.sh` (which
generates `/opt/xboard-rust/.env` with the passwords) and **before**
`systemctl start xboard-api` — the procedure from
`deploy/host/NOTES-postgres-redis.md` §2, which reuses the repo script
(it is host-safe: it only needs `psql` and the env vars):

```bash
# 1. Passwords come from the .env install.sh generated; the script reads
#    POSTGRES_MIGRATOR_PASSWORD / POSTGRES_APP_PASSWORD from the
#    environment (falling back to POSTGRES_PASSWORD).
set -a; . /opt/xboard-rust/.env; set +a
export POSTGRES_USER=postgres POSTGRES_DB=xboard

# 2. Create the database, then run the init script from the repo checkout
#    (or copy deploy/postgres/01-init-roles.sh to the host first).
#    -E preserves the exported passwords into the postgres user's shell.
#    The script is idempotent — safe to re-run.
sudo -u postgres createdb xboard
sudo -u postgres -E bash deploy/postgres/01-init-roles.sh

# 3. Confirm the roles + extension exist
sudo -u postgres psql -d xboard -c '\du' -c '\dx'
```

Verify the two roles can connect with their own credentials before going
further — a wrong password here surfaces later as a startup failure:

```bash
PGPASSWORD='<app-password>' psql -h 127.0.0.1 -U xboard_app -d xboard -c 'SELECT 1;'
PGPASSWORD='<migrator-password>' psql -h 127.0.0.1 -U xboard_migrator -d xboard -c 'SELECT 1;'
```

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
# UPDATE_SIGNING_PUBLIC_KEY=<64-hex>  # optional override; empty/unset = compiled-in operator key
# UPDATE_ALLOW_PRERELEASE=0
# UPDATE_GITHUB_TOKEN=                # optional, avoids unauthenticated rate limits
# UPDATE_HEALTH_TIMEOUT_SECS=120
```

Why each updater variable is set on host — and which defaults are
already host-safe (Worker B, uncommitted at the time of writing):

| Variable | Code default if unset | Why it is set anyway |
|---|---|---|
| `XBOARD_PID_FILE` | `<XBOARD_INSTALL_ROOT>/run/xboard-api.pid` when an install root is set, else `/app/run/xboard-api.pid` (`crates/api/src/main.rs:59-85`, `update_apply.rs:234-239`) — the API writer and the updater default now agree, never a hardcoded legacy container path on a host install | The unit sets it explicitly via `Environment=` (which wins over `EnvironmentFile`), so the value is pinned, not derived |
| `UPDATE_DIR` | `<XBOARD_INSTALL_ROOT>/data/updates` when an install root is set, else `/app/data/updates` (`crates/core/src/services/update.rs:443-461`) — the legacy `/app/...` default applies only when no install root is given and is unsupported | Set explicitly in `env.example` so the location is visible, not implicit |
| `UPDATE_RESTART_STRATEGY` | auto-detect can select legacy container/direct strategies in code (`update_apply.rs:154-176`); neither is the supported systemd path | **This one is load-bearing and must be set.** An unset value can silently pick `direct` — the updater SIGTERMs the pidfile pid and spawns the new binary itself, bypassing systemd entirely; systemd then sees its child die and restarts the old binary, or two APIs fight over port 7001. Auto-detection cannot tell a systemd host from a no-systemd host (proven by the test `restart_strategy_from_env_prefers_explicit_value`). The unit sets it via `Environment=` as well as `env.example` |
| `XBOARD_INSTALL_ROOT` | parent of the running CLI binary's dir (`update_apply.rs:212-221`) | Correct on host when the CLI lives in `/opt/xboard-rust/bin` — set explicitly so the value is pinned, not derived |
| `UPDATE_SYSTEMD_UNIT` | `xboard-api` (`update_apply.rs:253`) | Correct by default; set explicitly (unit `Environment=` + `env.example`) for the same reason |

## 5. Build from source + install

### 5.1 Build

From the repo checkout (example path `/usr/local/src/xboard-rust`).
`deploy/host/install.sh` runs this build itself (see §5.2) and checks
the toolchain first (cargo ≥ 1.85, node ≥ 22, pnpm, openssl) — the
commands below are the manual equivalent:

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

The script is idempotent — safe to re-run for upgrades. It checks the
toolchain (cargo ≥ 1.85, node ≥ 22, pnpm, openssl), creates the `xboard`
user and the `/opt/xboard-rust` layout, builds the backend and both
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

**Manual fallback (fully copy-pasteable, no script dependency):**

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
sudo cp /usr/local/src/xboard-rust/deploy/host/env.example /opt/xboard-rust/.env   # then edit per §4
sudo chown -R xboard:xboard /opt/xboard-rust
sudo chmod 755 /opt/xboard-rust/bin/xboard-api /opt/xboard-rust/bin/xboard-cli
sudo chmod 600 /opt/xboard-rust/.env
```

The updater swaps `bin/xboard-api`, `bin/xboard-cli`, `web-user/dist`,
`web-admin/dist`, `migrations/` (`SWAP_ENTRIES`,
`update_apply.rs:1072-1079`) — so the service user must own all five
paths, and `pg_dump`/`pg_restore` must be on that user's `PATH`
(`postgresql-client-18` installs them system-wide, so this is normally
already true).

### 5.3 First run — `xboard-cli install`

Before the first start, create the admin account and initialise
`secure_path` + `server_token` (usage text,
`crates/api/src/bin/xboard-cli.rs:17-22`). On a fresh install,
`install.sh` prints the exact command at the end of its run — it takes
`--email` etc. only on a re-run when the service is already running, and
saves the generated admin password to
`/opt/xboard-rust/credentials.txt` (0600, root-only). Run the printed
command from the install root so dotenv picks up `.env`
(`xboard-cli.rs:315` loads `.env` from the current working directory),
as the service user:

```bash
cd /opt/xboard-rust
sudo -u xboard ./bin/xboard-cli install --email <admin-email>
```

- Omit `--password` / `--server-token` to auto-generate them. **Generated
  secrets print ONLY on an interactive terminal** — never to piped or
  logged stdout (R-L24). Run this command in a real terminal and save
  the output when it appears.
- `install` also runs the PostgreSQL migrations, so it is safe to run
  before the first API start (it is the same migration runner the API
  uses on startup — see §6.1).

## 6. systemd unit — install, enable, start

**Unit file:** `deploy/host/xboard-api.service` — installed by
`install.sh` (which rewrites `/opt/xboard-rust` if `--dir` points
elsewhere). Contents below are the shipped file, verbatim in substance;
if the file and this guide ever disagree, the file wins:

```ini
[Unit]
Description=xboard-rust panel (Rust API + React SPAs)
After=network-online.target postgresql.service
Wants=network-online.target
# After=redis-server.service

[Service]
Type=simple
User=xboard
Group=xboard
WorkingDirectory=/opt/xboard-rust
EnvironmentFile=/opt/xboard-rust/.env
Environment="UPDATE_RESTART_STRATEGY=systemd"
Environment="UPDATE_SYSTEMD_UNIT=xboard-api"
Environment="XBOARD_PID_FILE=/run/xboard-rust/xboard-api.pid"
ExecStart=/opt/xboard-rust/bin/xboard-api
Restart=always
RestartSec=5
KillSignal=SIGTERM
TimeoutStopSec=30
RuntimeDirectory=xboard-rust
UMask=0027
LimitNOFILE=65535

# Hardening. ProtectSystem=strict mounts everything read-only except the
# ReadWritePaths below. The API itself only writes data/ (themes, staged
# updates, update state) and bin/ (the self-update binary swap) — but the
# detached updater runs as the API's child in the SAME sandbox, and its
# atomic swap also replaces web-user/dist, web-admin/dist and migrations/,
# so those three must be writable too: with only data/ + bin/ writable,
# every host `update apply` fails at the web-dist swap step (binaries
# already swapped, then automatic rollback). .env, rules/ and the rest of
# the install root stay read-only: the updater never writes them (.env is
# only ever restored on rollback, best-effort, and an apply never
# modifies it).
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/opt/xboard-rust/data /opt/xboard-rust/bin /opt/xboard-rust/web-user /opt/xboard-rust/web-admin /opt/xboard-rust/migrations
PrivateTmp=true
ProtectHome=true
PrivateDevices=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true

[Install]
WantedBy=multi-user.target
```

Why each line matters (grounded, not boilerplate):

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
- `Environment="UPDATE_RESTART_STRATEGY=systemd"` (and the other two)
  — unit `Environment=` wins over `EnvironmentFile`, so these three
  values cannot be accidentally overridden by an `.env` edit; the same
  values are also in `env.example` so `xboard-cli` runs from a shell see
  identical values.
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
- Hardening (`ProtectSystem=strict` + `ReadWritePaths`) — the API only
  ever writes to `data/` and `bin/`; the detached updater (the API's
  child, same sandbox) additionally writes `web-user/`, `web-admin/` and
  `migrations/` during the self-update swap, so those are writable too.
  Everything else it needs is read-only by design (`.env`, `rules/`).
- No `PIDFile=` directive is required: systemd tracks the main process
  itself (`Type=simple`); the pidfile under `/run` exists for the
  *updater*, not for systemd.

Install + start (install.sh does this; manual equivalent):

```bash
sudo cp /usr/local/src/xboard-rust/deploy/host/xboard-api.service /etc/systemd/system/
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
curl -s http://127.0.0.1:7001/api/v1/health; echo
# expect: HTTP 200 with "database":"ok" in the body — the endpoint runs
# SELECT 1 (crates/api/src/lib.rs:75-98) and answers 503 when the DB is
# unreachable. (The body is an ApiEnvelope around HealthStatus; check the
# database field, not the exact envelope shape.)

# 2. Migrations actually applied (11 files at this HEAD)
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

If `RUN_MIGRATIONS=0` is ever set, migrations do **not** run on startup
and must be run by hand (`xboard-cli install` or the hidden
`xboard-cli __run-migrations`, which the updater uses internally — "never
run by hand except for recovery", `xboard-cli.rs:126-129`).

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
exactly `start` / `stop` / `restart` on `xboard-api.service` plus
`start` on `xboard-migrate.service`, and nothing else. What the
staging checklist (`docs/self-update.md` §7) still
has to prove on a real host is that the rule as installed actually lets
the admin-UI-triggered apply restart the service.

Alternatives, in order of preference: (1) the shipped polkit rule;
(2) run the service as root (not recommended — the updater then also
runs as root); (3) a `systemd-run`/sudo wrapper — **not** supported by
the updater code, which calls bare `systemctl`. Do not invent a wrapper
and expect the updater to use it.

## 7. Reverse proxy — Caddy and nginx

The panel listens on one port (7001 by default) and serves the API
(`/api/*`), the user portal (`/`), the admin console
(`/{secure_path}/`, default `/admin`), theme assets (`/theme/…`), and
subscription links (`/{subscribe_path}/{token}`, default `/s/{token}`)
from it (`crates/api/src/spa.rs:386-390`). The proxy is therefore a
straight pass-through — no path routing. Point the proxy at
`127.0.0.1:7001` and set `APP_HOST=127.0.0.1` in §4 so the panel is not
directly reachable.

Worker A's example files are `deploy/host/Caddyfile` and
`deploy/host/nginx.conf`. The configs below are those files' contents;
they work standalone.

### 7.1 Caddy

```caddy
# deploy/host/Caddyfile
panel.example.com {
    reverse_proxy 127.0.0.1:7001 {
        # R2-M1 / R3-M1: strip any client-supplied `CF-Connecting-IP`.
        # Caddy passes the header through untouched, and the API only
        # honours it from `CLOUDFLARE_TRUSTED_PROXIES` — but a forged
        # value must never even reach the app on a non-Cloudflare
        # deployment. Keep this strip: in this deployment the API's
        # peer is Caddy (loopback), never a Cloudflare edge node, so
        # the header is unreachable anyway — real-IP attribution
        # behind Cloudflare comes from the XFF walk with the edge
        # ranges in `TRUSTED_PROXIES` (§4), not from this header.
        header_up -CF-Connecting-IP
    }

    # Forward the client IP: the panel only honours X-Forwarded-For /
    # X-Real-IP from TRUSTED_PROXIES (config.rs:108). Caddy sets
    # X-Forwarded-For itself; a same-host Caddy is trusted by default
    # (loopback, R-M1), and TRUSTED_PROXIES=127.0.0.1/32 in §4 states it
    # explicitly.
}
```

```bash
sudo cp /usr/local/src/xboard-rust/deploy/host/Caddyfile /etc/caddy/Caddyfile   # or `import` it; adapt path to your Caddy install
sudo systemctl reload caddy
curl -s https://panel.example.com/api/v1/health; echo
```

### 7.2 nginx

```nginx
# deploy/host/nginx.conf
# TLS termination (certbot or your own certs) is outside this file: add
# `listen 443 ssl;` + ssl_certificate(_key) and redirect port 80 to 443
# once certificates exist. The panel itself serves plain HTTP.
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 80;
    server_name panel.example.com;

    # Theme uploads are capped at 10 MiB by the app
    # (MAX_THEME_ARCHIVE_BYTES in crates/core/src/services/theme.rs).
    # 12m leaves room for multipart overhead; anything larger is rejected
    # by nginx with 413 before it reaches the app.
    client_max_body_size 12m;

    location / {
        proxy_pass http://127.0.0.1:7001;
        proxy_http_version 1.1;

        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # R2-M1 / R3-M1: clear any client-supplied `CF-Connecting-IP`
        # (nginx forwards request headers through by default). Keep
        # this line: in this deployment the API's peer is nginx
        # (loopback), never a Cloudflare edge node, so the header is
        # unreachable anyway — real-IP attribution behind Cloudflare
        # comes from the XFF walk with the edge ranges in
        # `TRUSTED_PROXIES` (§4), not from this header.
        proxy_set_header CF-Connecting-IP "";

        # WebSocket upgrade (node /ws + /api/v2/server/ws).
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;

        # Node WebSockets are long-lived; the default 60s read timeout
        # would drop idle node connections.
        proxy_read_timeout 3600s;
        proxy_send_timeout 60s;
    }
}
```

```bash
sudo cp /usr/local/src/xboard-rust/deploy/host/nginx.conf /etc/nginx/sites-available/xboard-rust
sudo ln -s /etc/nginx/sites-available/xboard-rust /etc/nginx/sites-enabled/xboard-rust
sudo nginx -t && sudo systemctl reload nginx
curl -s http://127.0.0.1:7001/api/v1/health; echo   # direct check first
curl -s https://panel.example.com/api/v1/health; echo
```

Notes:

- `client_max_body_size 12m` leaves room for multipart overhead above
  the app's 10 MiB theme-upload cap (WS3); anything larger is rejected
  by nginx with 413 before it reaches the app.
- If the proxy runs on another host (not loopback), `TRUSTED_PROXIES`
  in §4 must list the proxy's IP/CIDR, not `127.0.0.1/32`, or the panel
  ignores the forwarded client IP (rate limiting and audit logs then
  see the proxy's IP for every request).
- If Cloudflare sits in front of the proxy (R3-M1), `TRUSTED_PROXIES`
  must ALSO list Cloudflare's published edge ranges (in addition to
  loopback/the proxy): the XFF walk only skips the edge hop when it is
  trusted. `CLOUDFLARE_TRUSTED_PROXIES` does not do this job in this
  topology — it only applies when the API directly faces Cloudflare
  with no reverse proxy — and the `CF-Connecting-IP` strip stays in
  place either way.
- The admin console path is dynamic (`/{secure_path}/`) — do not add
  location blocks that assume `/admin`; the proxy must pass all paths
  through unchanged.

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
6. Migrations with the **new** binary (`xboard-cli __run-migrations`).
7. Restart via `systemctl restart xboard-api` (§6.2 permission applies),
   then the health gate: 120 s, 3 consecutive HTTP 200s from
   `http://127.0.0.1:7001/api/v1/health`. On failure: automatic rollback
   to the snapshot, restart, health-gate again.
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
§4/§7): the key ceremony is complete and the production Ed25519 public
key is committed in source (unset/empty `UPDATE_SIGNING_PUBLIC_KEY`
uses it; the env var is only an override). Remaining operator steps:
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
  directory, dump 0600, `pg_restore --list` verified, sha256 sidecar,
  keep newest 14, optional operator off-site command
  (`BACKUP_OFFSITE_CMD`, e.g. rclone). Install commands are in the
  script header. Restore is manual and single-transaction
  (`pg_restore --clean --if-exists --single-transaction --exit-on-error`).
- **Panel backup (before any upgrade or cutover):** `pg_dump` of the
  `xboard` database (custom format) + a copy of `/opt/xboard-rust/.env`
  + a copy of `/opt/xboard-rust/data/` (update state/backups, themes).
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
- `deploy/postgres/01-init-roles.sh` — role + pgvector init (exists; runs on host as documented in §3.1).
- `docs/self-update.md` — the updater runbook (§2 systemd strategy, §7 host staging checklist).
- `docs/migration-cutover.md` — cutover / rollback runbook (migration, not self-update).
- `deploy/host/env.example` — host env template.
