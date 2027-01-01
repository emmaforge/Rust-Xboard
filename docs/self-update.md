# Self-Update — Operator Runbook (WS5)

**Status:** code-complete in the fork, **staging-unverified**. Nothing in this
document has been proven against a real host install, a real GitHub release, or
a real database — see [What is UNVERIFIED](#what-is-unverified).

## 1. Architecture

The panel is a single Rust binary (`xboard-api`) plus two React SPAs served
from disk, deployed as one systemd service on a Linux host. Docker
deployment is not provided or supported by this fork. A process cannot reliably replace its own running image, so the
update is split in two:

| Piece | Owner | What it does |
|---|---|---|
| Engine (`crates/core/src/services/update.rs`) | WS5 Worker A | GitHub Releases check, download, SHA-256 + Ed25519 verification, preflight helpers (disk, lock, `pg_dump` command), 24 h check cache, shared `state.json` |
| Detached CLI (`crates/api/src/bin/update_apply.rs`, `xboard-cli update …`) | WS5 Worker B (this workstream) | Tarball extraction, PG backup, snapshot, atomic swap, migrations with the NEW binary, restart, health-gated rollback |
| Admin API routes (`crates/api/src/routes/admin/update.rs`) | WS5 Worker C | HTTP trigger/status for the admin UI; spawns the detached CLI |
| CI release signing (`.github/workflows/release.yml`) | WS5 Worker D | Signs `SHA256SUMS.txt` (raw Ed25519) at release time |
| Host deployment (`deploy/host/`) | WS5 Worker B | systemd unit, install layout, and restart permission so the swap is possible |

Update flow (mirrors the original PHP `UpdateService::executeUpdate` —
DB backup → code → migrations → restart — but with a tarball instead of
`git pull`, and a health-gated rollback the PHP flow never had):

```
update check     → GitHub Releases of UPDATE_REPO, semver vs Cargo version
update download  → tarball + SHA256SUMS.txt + .sig → verify → extract to
                    <UPDATE_DIR>/<tag>/payload, checksum files saved for
                    later re-verification
update apply     → lock → re-verify staged bundle → disk preflight →
                    pg_dump FIRST (fail closed) → snapshot binaries/.env/
                    `.version`/migrations → atomic swap (per-file
                    rename, copy-then-rename across filesystems, + fsync) →
                    write `.version` → stop API → run embedded migrations
                    with the new CLI → restart API → poll /api/v1/health
                    (120 s by default, 3 consecutive HTTP 200s with the
                    expected version and database reachable) →
                    on failure: restore backups, restart, health-gate again
update rollback  → manual: same restore path as automatic rollback.
                    A second rollback with no intervening apply is refused
                    (backups are consumed by the first one).
update status    → shared state.json + apply.json + update.* settings
```

State lives in three places: shared `<UPDATE_DIR>/state.json` (API + CLI),
CLI-owned `<UPDATE_DIR>/apply.json` (rollback detail: swap steps, backup
paths), and the settings store (`update.state`, `update.current_version`,
`update.target_tag`, `update.error`, `update.updated_at`). The on-disk files
are the source of truth; the settings mirror is best-effort.

## 2. Supported deployment: bare metal / systemd

Docker deployment is not provided or supported by this fork. Legacy
container-related code paths may still exist in the updater, but they are
not a supported deployment mode; use the host layout below.

- Set `XBOARD_INSTALL_ROOT` (install tree), `XBOARD_BIN_DIR` (binaries),
  `XBOARD_PID_FILE` (pidfile the API writes), `UPDATE_DIR` (staging/state),
  `UPDATE_RESTART_STRATEGY=systemd`, and `UPDATE_SYSTEMD_UNIT=xboard-api`
  (default). The updater runs `systemctl restart xboard-api` and polls
  `http://127.0.0.1:$APP_PORT/api/v1/health` from the same host.
  The [API unit](../deploy/host/xboard-api.service) loads `.env`, then sets
  the update strategy, systemd unit name and pidfile in `ExecStart` as it
  launches `bin/xboard-api`. Keep the values above in `.env` for CLI calls.
- `UPDATE_DIR` is written into `.env` by `deploy/host/install.sh`
  (`<install_root>/data/updates`); if it is ever unset it defaults to
  `<XBOARD_INSTALL_ROOT>/data/updates`. Likewise the pidfile default is
  `<install_root>/run/xboard-api.pid` when `XBOARD_PID_FILE` is unset.
  The unit sets `XBOARD_PID_FILE=/run/xboard-rust/xboard-api.pid`
  explicitly, so the default is only a fallback. Legacy `/app/...`
  defaults in code are unsupported and must not be relied on.
- The `.version` marker is maintained by the updater itself (written
  after the swap, restored on rollback). It is a harmless extra file in
  the host `bin/` directory and a rollback input.
- `pg_dump`/`pg_restore` must be installed on the host: the updater
  fails CLOSED without them. `deploy/host/install.sh` checks for
  `pg_dump` and warns when it is missing; the operator installs the
  client package (`apt install postgresql-client`, see
  `deploy/host/NOTES-postgres-redis.md`).
- Sandboxing: the detached updater runs as the API's child, inside the
  unit's `ProtectSystem=strict` sandbox, so the unit's `ReadWritePaths`
  includes the install root so the updater can rename directories within
  it. This lets the trusted service user write the install tree, including
  `.env` and `rules/`.
  The `systemctl restart` the updater runs as the `xboard` user needs
  the polkit rule shipped next to the unit; without it every apply
  fails at the restart step.
- `KillMode=process` in the unit is load-bearing (re-audit H-HOST-1):
  the updater is spawned via `setsid` — a new session, but the SAME
  cgroup. Systemd's default `KillMode=control-group` SIGTERMs every
  process in the cgroup on `systemctl stop`/`restart`, including the
  updater, so every host apply would die at the restart step (before
  the health gate and the `Applied` recording) and every `--restore-db`
  rollback would die at `systemctl stop` (before `pg_restore`).
  `KillMode=process` signals only the main process. Do not use
  `KillMode=mixed` (remaining processes get SIGKILL `TimeoutStopSec`
  after the stop begins).
- Rollback under systemd restarts via `systemctl restart xboard-api`
  (same as the forward restart) and restores the `.version` marker from
  the snapshot. No supervisor-pause marker is used: systemd does not
  relaunch a unit stopped with `systemctl stop`, so a PG restore runs
  with no writer live.
- `UPDATE_RESTART_STRATEGY=direct` (no systemd): the updater SIGTERMs the
  pidfile pid and spawns the new binary itself, logging to
  `<UPDATE_DIR>/xboard-api.log`.
- Strategy auto-detection cannot distinguish a systemd host from a host
  without systemd, so a systemd host must set
  `UPDATE_RESTART_STRATEGY=systemd` explicitly (the unit does). Legacy
  container auto-detection in code is unsupported.

## 3. Update channel configuration

| Variable | Meaning | Default |
|---|---|---|
| `UPDATE_REPO` | GitHub repo slug `owner/repo`. **Unset ⇒ check reports "not configured", apply refuses.** Never defaults to upstream `huangming774/rust-xboard` — updating from upstream would overwrite fork changes. | *(unset)* |
| `UPDATE_SIGNING_PUBLIC_KEY` | 64 hex chars (32 raw bytes). A different key takes effect only with `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1`. A malformed key fails verification when the override is enabled. | Compiled-in operator key |
| `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE` | Explicitly permit `UPDATE_SIGNING_PUBLIC_KEY` to replace the compiled-in trust anchor. | Disabled |
| `UPDATE_ALLOW_PRERELEASE` | `1` to offer prereleases. | `0` (skip prereleases) |
| `UPDATE_DIR` | Staging/state dir. | `<XBOARD_INSTALL_ROOT>/data/updates` when unset and an install root is set |
| `UPDATE_GITHUB_TOKEN` | Optional token (avoids the unauthenticated GitHub rate limit). | *(unset)* |
| `UPDATE_RESTART_STRATEGY` | `systemd` (supported) / `direct` (no systemd). Legacy container strategy values are unsupported. | Set `systemd` explicitly (see §2) |
| `UPDATE_SYSTEMD_UNIT` | systemd unit for the systemd strategy. | `xboard-api` |
| `UPDATE_HEALTH_TIMEOUT_SECS` | Health-gate timeout. | `120` |
| `XBOARD_INSTALL_ROOT` / `XBOARD_BIN_DIR` / `XBOARD_PID_FILE` | Host install layout (`/opt/xboard-rust`, `/opt/xboard-rust/bin`, `/run/xboard-rust/xboard-api.pid`). When `XBOARD_PID_FILE` is unset the pidfile defaults to `<install_root>/run/xboard-api.pid`. | See §2 |

Current version is the workspace Cargo version (`0.3.0`); release tags
compare as semver after stripping a leading `v`. Assets are
`xboard-rust-<tag>-linux-amd64.tar.gz` / `linux-arm64.tar.gz` per runtime
arch, plus `SHA256SUMS.txt` and `SHA256SUMS.txt.sig` (raw 64-byte Ed25519
signature over the exact bytes of `SHA256SUMS.txt` — NOT base64, NOT
minisign).

## 4. Key ceremony (operator-led — do NOT automate)

Ceremony completed by the
operator 2026-12-11: public key committed in source; the private key
must be present as the GitHub `UPDATE_SIGNING_KEY` secret before the
first release is cut.

1. **Generate once, on a trusted machine — never in CI, never in the repo:**
   ```bash
   openssl genpkey -algorithm ED25519 -out signing-key.pem
   chmod 600 signing-key.pem
   openssl pkey -in signing-key.pem -pubout -outform DER \
     | tail -c 32 | od -An -tx1 -v | tr -d ' \n'
   # → 64 lowercase hex chars (cross-check with
   #   openssl pkey -in signing-key.pem -pubout -text -noout)
   ```
2. **Public key goes to:** the compiled-in default
   (`DEFAULT_UPDATE_SIGNING_PUBLIC_KEY` in
   `crates/core/src/services/update.rs`, committed by the operator, not by
   any worker) and/or the panel host's `UPDATE_SIGNING_PUBLIC_KEY` env var.
    The compiled-in default carries the operator's key. To use a different
    key from `.env`, also set `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1`.
    Verification fails with a malformed enabled override. Use the release's
    `UPDATE_SIGNING_PUBLIC_KEY` asset only to cross-check your trusted key.
3. **Private key goes to:** the GitHub repository secret
   `UPDATE_SIGNING_KEY` (paste the full PEM). Never commit it, never paste
   it into chat/logs/tickets. Keep an offline backup — loss means future
   releases cannot be signed with this key.
4. **First release after the workflow lands FAILS until the secret is set**
   (fail-closed by design).
5. **Rotation:** generate a new keypair; update the public key in code
   or configure and enable the override in `.env`. Deploy the new key
   before cutting the next release. Restart the service after editing `.env`,
   replace the GitHub secret; cut the next release. Old releases remain
   verifiable ONLY under the old public key — after rotation, rollback to a
   pre-rotation release is blocked by signature verification. Keep the old
   private key until no further release will ever be signed with it.

## 5. Apply sequence in detail

1. **Lock** — `<UPDATE_DIR>/update.lock` (`pid` + timestamp). A second
   apply refuses (`update already in progress`). A lock whose pid is dead
   is stolen by the CLI on the next run, and the admin API route clears a
   stale lock the same way (by pid) before refusing — a crashed apply no
   longer wedges the admin UI at 422 until someone deletes the lockfile
   by hand. A settings state that still says active after its lock went
   stale is reset to `Failed` by the route as well.
2. **Resolve + re-verify** — staged bundle for the tag (or the latest
   applicable release). Hashes + signature are re-verified from the saved
   checksum files even for a bundle staged earlier.
3. **Preflight** — free disk ≥ 3× tarball + 64 MiB (engine rule);
   `pg_dump` runnable.
4. **PG backup FIRST** — `pg_dump --format=custom` to
   `<UPDATE_DIR>/backup/<tag>-<timestamp>-<pid>/db-backup.dump`, via the engine's command
   builder. The password travels via `PGPASSWORD`, never on the command
   line. A missing/failed backup fails the apply CLOSED — no backup, no
   update.
5. **Snapshot** — current `xboard-api`, `xboard-cli`, `.env` (when present),
   the `.version` marker (when present — rollback restores it with the
   restored binaries),
   `migrations/` into the same backup dir, with a hash manifest that
   covers every snapshotted file including each migration file.
6. **Swap** — per file/dir: move target → backup, move staged →
   target, fsync the parent directory. Moves are renames on the fast
   path and copy-then-rename within the target filesystem when the staged
   payload and the target live on different filesystems (a rename-only
   swap fails there with `EXDEV`). Plan validated before the first move; each completed step is
   persisted to `apply.json` immediately, so a crash mid-swap is still
   invertible. Binaries are chmod 0755 after the move. After the swap
   the updater writes `<bin_dir>/.version`
   (`/opt/xboard-rust/bin/.version` in the reference layout) with the new
   version. The marker is kept in step by the updater and restored on
   rollback. Swapped
   set: `xboard-api`, `xboard-cli`, `web-user/dist`, `web-admin/dist`,
   `migrations/`, plus optional `deploy/host/` templates and
   `bin/xboard-backup.sh` when the bundle carries them. `rules/` is
   compile-time embedded; systemd units/polkit under /etc are NOT
   updated by self-update (install.sh owns them) -- the rollback
   acceptance marker is read directly by the migration code, so an
   old unit cannot strand a rollback.
7. **Stop and migrate** — after the swap, confirm the API stopped before
   the new `xboard-cli __run-migrations` runs its embedded migrations.
   A stop or migration error enters rollback. The systemd migration unit
   also checks migrations before API starts. The API service itself launches
   with `RUN_MIGRATIONS=false`.
8. **Restart** — restart the API after migrations succeed (§2).
9. **Health gate** — poll `/api/v1/health`, with a 120 s default timeout.
   Require 3 consecutive HTTP 200 responses reporting the expected new
   version. The endpoint runs a `SELECT 1` against the database pool
   (2 s timeout) and answers 503 when the DB is unreachable, so a new
   binary that boots but cannot reach Postgres fails the gate instead of
   being marked `Applied`. On success the update is `Applied`; on failure
   the updater rolls back automatically (below).

### Rollback policy

- **Automatic:** any failure at/after the swap restores the per-step
  backups (reverse order), restores `.env` and the `.version` marker from
  the snapshot, restarts the API, and health-gates again. Success ⇒
  `RolledBack`; if the old version is not healthy after rollback, state
  is `Failed` with a CRITICAL message — manual intervention is required
  (see §7). Before inverting anything, the updater verifies every
  completed step's backup exists (and is non-empty for files); a missing
  backup refuses the rollback with the install tree untouched. Each step
  is marked not-completed the moment it is inverted, so a second rollback
  finds no consumable backup and is refused — it can never strand a
  target in `*.rollback-trash`.
- **PG restore:** ONLY when the new migration is not backwards-compatible,
  and only with `--restore-db` (apply/rollback). **Default: do NOT restore
  PG.** Migrations must be backwards-compatible by policy. When a restore
  does run, the old API is stopped FIRST with `systemctl stop
  xboard-api`, because restoring while the API serves
  can lose or conflict with concurrent writes.
- **Manual:** `xboard-cli update rollback [--restore-db]` restores from
  `apply.json`. The snapshot dir is also the operator's safety net for
  hand recovery. A second `update rollback` with no apply in between is
  refused ("already rolled back"); the previous apply's record is
  preserved as `apply-<tag>.json` before a new apply overwrites
  `apply.json`, so the first (failed) apply's rollback record survives a
  second apply. Old `backup/<tag>-<timestamp>-<pid>/` trees are pruned at the start of each
  apply, keeping the 3 most recent plus the one the current `apply.json`
  references.

### Migration policy: expand-then-contract

Migrations shipped in a release must be **backwards-compatible** with the
previous binary (expand-then-contract): a release may only ADD columns /
tables / nullable fields, never rename/drop/retype in the same release
that the old binary might still run against during rollback. Contract
steps go in a later release. This is policy, documented here, not enforced
in code — the rollback guarantee (old binary + new schema = still healthy)
depends on it.

## 6. Failure modes and what to do

| Symptom | Likely cause | Action |
|---|---|---|
| `check` says "not configured" | `UPDATE_REPO` unset | Set it to the fork's repo in `.env`, restart `xboard-api` |
| `check` fails / `check_error` set | GitHub unreachable, rate limit, bad repo slug | Check network, set `UPDATE_GITHUB_TOKEN`, verify slug |
| Download fails verification | Wrong/missing public key, tampered or unsigned release, release missing `SHA256SUMS.txt(.sig)` | Verify the key ceremony (§4); check the release assets on GitHub; never bypass verification |
| `apply` refuses: lock held | Another apply running (or a stale lock) | `update status`; if no apply is running, the lock is stale and is stolen automatically on the next run |
| `execute` refuses: signing public key not configured | An enabled, non-empty `UPDATE_SIGNING_PUBLIC_KEY` override is invalid, or there is no usable compiled-in operator key | Use an independently trusted public key and enable the override with `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1` if intentional (§4). To return to the compiled-in operator key, unset the override or leave it empty. A different key is ignored by default. After editing `.env`, restart `xboard-api`. The API refuses to proceed without a valid key |
| Second `update rollback` refused ("already rolled back") | The first rollback consumed the backups | Expected: a new apply is needed before another rollback; the previous apply's record is preserved as `apply-<tag>.json` for hand recovery |
| `check` fails with an error instead of "up to date" | Live GitHub check failed and no cached check exists | Check network / `UPDATE_GITHUB_TOKEN` / repo slug; previously this case wrongly reported "no update" |
| `apply` fails: disk space | Not enough free space under `UPDATE_DIR` | Free space (old staged dirs under `<UPDATE_DIR>/<tag>` and old backups under `<UPDATE_DIR>/backup/` are safe to delete when no apply is in progress) |
| `apply` fails: pg_dump missing/failed | `postgresql-client` absent, DB unreachable, wrong credentials | Install `postgresql-client` (`apt install postgresql-client`) so `pg_dump` is on PATH for the update user, then check `DATABASE_URL`/`MIGRATION_DATABASE_URL` and DB health |
| `apply` fails: migration failed | New migration errors against the live DB | The updater already rolled back before restarting. Inspect the migration error in the CLI output; fix the migration in a new release — do not hand-edit the DB |
| `apply` fails: health gate | New binary crashes / never serves / flaps | The updater already rolled back. Check `journalctl -u xboard-api` (systemd mode) or `<UPDATE_DIR>/xboard-api.log` (direct mode); confirm the old version is healthy (`update status`) |
| `RolledBack` but panel still down | Rollback restored the old binary but the health gate still fails | **Manual recovery:** check `journalctl -u xboard-api`; verify the old binary is in `/opt/xboard-rust/bin`; check the DB is reachable; restore the PG backup by hand only if the migration was not backwards-compatible: `pg_restore --clean --if-exists -d <db> <UPDATE_DIR>/backup/<tag>-<timestamp>-<pid>/db-backup.dump`; if the journal shows unknown-applied refusal, write the marker `data/migrate-allow-unknown.env` (`MIGRATION_ALLOW_UNKNOWN_APPLIED=1`, 0600, xboard-owned), `systemctl reset-failed xboard-api xboard-migrate.service`, then restart (see docs/migration-operations.md) |
| Panel down after rollback, journal shows polkit/`reset-failed` denied | Pure self-update machines never refresh `/etc/polkit-1/rules.d/49-xboard-api-restart.rules`; rules installed before round 8 lack the `reset-failed` verb for `xboard-api`/`xboard-migrate` | As root, refresh the rule from the install tree: `install -m 0644 /opt/xboard-rust/deploy/host/polkit-49-xboard-api-restart.rules /etc/polkit-1/rules.d/49-xboard-api-restart.rules` (or re-run `install.sh`), then `systemctl reset-failed xboard-api xboard-migrate.service && systemctl restart xboard-api`. The updater self-checks and warns with this command when the installed rule is stale |
| `update rollback` says "nothing to roll back to" | No swap recorded in `apply.json` (apply never reached the swap, or state was wiped) | Nothing to restore — the install tree was never modified. If the panel is down for another reason, diagnose it directly |

## 6b. Single-instance constraint + marker clearing

**One panel process per database (round-8 B8-P1-2).** The production
shape is a single host/systemd instance. In-process state (node
registry watermarks, device-sync coalescing, notification dedupe)
does not coordinate across processes, so a second instance against
the same DB will corrupt those views. At startup the API takes a
Postgres session advisory lock (`xboard-single-instance`); if
another instance holds it, the new process logs a loud warning and
`multi_instance_detected` shows in Admin → Updates / update status.
It deliberately does **not** fail closed: a rolling restart briefly
overlaps old and new processes, and bricking the new one would be
worse than warning. If you see the warning outside a restart
window, stop the extra instance.

**Marker clearing (round-8 F8-P1-3).** A successful apply clears
`data/migrate-allow-unknown.env` only after verifying every applied
migration is embedded in the target version. Rolling forward to an
intermediate version keeps the marker (status shows it) instead of
bricking the next start.

## 7. Staging checklist (before enabling on production)

1. Key ceremony (§4) is complete and the public key is committed in
   code. Remaining operator steps: confirm/set the GitHub
   `UPDATE_SIGNING_KEY` secret and set `UPDATE_REPO`. Cut a **test release**
   (e.g. a prerelease tag) and confirm the `publish` job signs it.
2. On a staging **host** (systemd layout, throwaway database):
   - `update check` with `UPDATE_REPO` unset reports "not configured";
     with the repo set it finds the test release.
   - `update download` stages under `/opt/xboard-rust/data/updates`
     (confirm no staging/state lands under legacy `/app` defaults);
     tamper with a staged tarball byte and confirm `apply` refuses
     (re-verification).
   - `update apply` end-to-end: PG backup file exists, snapshot exists,
     new version serves, `update status` shows `Applied`; confirm
     `systemctl restart xboard-api` was the restart mechanism
     (`systemctl status xboard-api` shows the new process).
   - **A bad release must not brick the panel:** publish a release whose
     binary exits immediately (or point the health gate at a dead port)
     and confirm automatic rollback via `systemctl restart` to a healthy
     old version, with the old `.version` marker restored in
     `/opt/xboard-rust/bin/`.
   - `update rollback` after a good apply restores the old version.
   - Second concurrent `apply` refuses (lock).
   - Confirm `pg_dump` is present for the `xboard` user
     (`sudo -u xboard pg_dump --version`); remove it and confirm
     `apply` refuses with the host-worded error (install
     `postgresql-client`).
   - **Admin-UI apply (the `systemctl` permission proof):** repeat the
     apply from Admin → Updates, not just the CLI. The detached updater
     runs `systemctl restart xboard-api` as the `xboard` user; only the
     UI-triggered apply proves the installed polkit rule
     (`deploy/host/polkit-49-xboard-api-restart.rules`; polkit ≥ 0.106 required)
     authorises it.
   - **Reboot survival:** `systemctl restart xboard-api` **and a full
     host reboot** both leave the self-updated panel healthy. Any
     reversion on host is a failure, not a known limitation.
   - **Restore without a supervisor marker + manual bypass:** during a
     `--restore-db` rollback, `systemctl stop` keeps the API down;
     confirm the unit stays `inactive (dead)` for the restore window.
     The bypass for a broken updater on host is a manual rebuild +
     restart to a known-good tag (`docs/host-deployment.md` §8.2);
     record the tag before the first production self-update.
3. Verify the signed release end-to-end on staging **before** enabling on
   production. Only then set `UPDATE_REPO` on the production host
   (the public key is compiled in. To override it, set both variables
   in §3 and restart the service after changing `.env`).
4. Keep a known-good source tag recorded before the first production
   self-update, so a manual rebuild + restart
   (`docs/host-deployment.md` §8.2) is available if the updater itself
   ever needs bypassing.

## 8. What is UNVERIFIED (sandbox)

- **Real systemd restart:** restart arms were tested with stub
  `systemctl` binaries, but never against a real host install with the
  real `xboard-api`, polkit rule, and cgroup behaviour.
- **Real GitHub release download:** no release exists (no remote, nothing
  pushed); check/download/apply against the live GitHub API have never run.
- **`pg_dump` execution:** the command is constructed (password via
  `PGPASSWORD`, never argv) and unit-tested for shape, but never executed
  against a real database; `pg_restore` likewise.
- **Real API restart + health gate:** the health poller was tested against
  a stub HTTP server (healthy / flapping / never-healthy), but never
  against a real API restart under systemd.
- **End-to-end apply/rollback:** swap/rollback logic was tested with fake
  binaries in temp dirs only. A full apply (backup → swap → migrate →
  restart → gate → rollback) has never run.
- **CI signing:** Worker D's workflow step was simulated locally with a
  throwaway keypair, never run on a GitHub runner. The ceremony is
  complete and the production public key is committed, but the
  `UPDATE_SIGNING_KEY` secret's presence and CI signing of a real
  release are still unverified.
- **Migration compat of any real release:** expand-then-contract is policy
  only; no release has been cut to prove it.

## 9. Files

- `crates/api/src/bin/update_apply.rs` — detached updater + `update` CLI.
- `crates/api/src/bin/xboard-cli.rs` — `update` subcommand wiring,
  `__run-migrations` hidden step.
- `crates/api/src/main.rs` — API pidfile.
- `crates/core/src/services/update.rs` — engine (Worker A).
- `deploy/host/` — systemd unit, host install script, env template,
  reverse-proxy examples, and polkit rules.


## Security gates (batch 4, 2026-12-28)

- **Step-up (H12):** `update/execute` and `update/rollback` require the
  admin password re-entered in the request body, plus a TOTP/recovery
  code when that admin has 2FA enabled. A stolen session token alone
  cannot trigger an update. Credentials are never logged or audited.
- **Anti-downgrade:** targets must be strictly newer than the running
  version at every entry point (admin API, CLI download, engine
  download); prerelease targets require `UPDATE_ALLOW_PRERELEASE=1`.
- **Host allowlist:** `UPDATE_API_BASE_URL` must be https on
  `api.github.com` (loopback http is a test-only exception); asset
  downloads and every redirect hop must stay on the GitHub release
  host allowlist. Overriding the embedded signing key additionally
  requires `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1`.
- **Stopped migration + version gate (M50):** apply stops the API
  before running migrations and the health gate requires the new
  version string in `/api/v1/health`. On migration/health failure the
  binaries roll back; the database is restored only with explicit
  `--restore-db` (expand-then-contract default), and the log says so.
- **Backups (H13):** pre-update dumps are 0600 in a 0700 tree, verified
  with `pg_restore --list` before the swap, and restores run
  `--single-transaction --exit-on-error`. Scheduled/off-site backups:
  `deploy/host/xboard-backup.{sh,service,timer}`.
