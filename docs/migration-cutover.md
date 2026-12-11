# Migration cutover / rollback runbook

**Status:** WS2 Step 4 — runbook written 2026-12-07. **Not yet executed.**
The cutover has not happened; rehearsals have not run. Every value marked
`PIN AT REHEARSAL 1` is a placeholder the operator must fill in from
rehearsal 1 before this runbook is used live. Do not run a cutover from
this document until the go/no-go gate (§ Go / no-go gate) is green.

**Principle:** the migration is one-way. There is no PG → MySQL
back-migration and none is planned. "Rollback" means **revert traffic to
the PHP panel**, not migrate data back. Anything created on the Rust side
after cutover exists only in Postgres and must be manually re-entered on
the PHP panel if rollback happens (§ Rollback).

## Variable block — fill in at rehearsal 1, then freeze

| Variable | Value | Status |
|---|---|---|
| `PANEL_HOST` | Rust panel host (SSH host / IP the operator uses) | PIN AT REHEARSAL 1 |
| `PANEL_USER` | SSH user on `PANEL_HOST` (the user, or the operator) | PIN AT REHEARSAL 1 |
| `BUNDLE_DIR` | Directory on `PANEL_HOST` holding the bundle, e.g. `/root/xboard-migration` | PIN AT REHEARSAL 1 (proposed default `/root/xboard-migration`) |
| `PHP_PANEL_HOST` | Host/container of the live PHP panel (for `artisan down`, MySQL dump) | PIN AT REHEARSAL 1 |
| `PROXY_SWITCH` | Exact commands to point the reverse proxy at the Rust panel (port 7001) and back | PIN AT REHEARSAL 1 (proxy type + commands unknown until rehearsal) |
| `CUTOVER_WINDOW` | Date + start time (off-peak, Asia/Shanghai), length from rehearsal 2 timing + 30-min buffer, rounded up to the next hour | PIN AT REHEARSAL 2 |
| `ROLLBACK_DEADLINE` | Cutover time + 48h (default; user confirms) | User confirms before cutover |
| `GATEWAY_LIST` | Gateways configured on the panel, each with sandbox status | PIN AT REHEARSAL 1 |

## Pre-cutover checklist (all must be checked, in order)

- [ ] Rehearsal 2 green: `rehearsal-2-verify.json` exit 0, smoke suite
      green, wall-clock recorded.
- [ ] Pre-flight queries re-run against a fresh snapshot; duplicate /
      orphan / unconverted-period counts are 0 or have signed-off reports.
- [ ] Orphan-plan report reviewed: every order in
      `orphan_plan_orders` is a genuine orphan (old plan id gone), the
      sentinel plan ("已删除套餐") is understood by support (it will appear
      on old orders in the admin UI).
- [ ] Hidden-plan list reviewed: every plan in `hidden_plans` is one the
      user agreed to hide; no plan the user sells is on it.
- [ ] Per-gateway `config` compatibility verified (sandbox callback per
      gateway in rehearsal 2, or an explicit user-signed exception for a
      gateway with no sandbox).
- [ ] Node-compat spot check done (Rust panel serving one xbnode node in
      staging — separate workstream, but a cutover gate all the same).
- [ ] Backups taken and verified restorable (see § Backups): MySQL dump
      of the PHP panel, `pg_dump` of the production Postgres (pre-import
      state), bundle tarball + `.sha256` stored off-host.
- [ ] Rollback decision deadline agreed with the user (default +48h) and
      written in the variable block.
- [ ] Maintenance window announced to users (panel notice + any channel
      the user normally uses), with the expected downtime from rehearsal 2.
- [ ] The user has the bundle tarball + its `.sha256` file in hand and has
      done the upload step once already in rehearsal 2 (§ User-led upload).
- [ ] Operator has the exact import command: the v2 directory form
      `xboard-cli migrate-from-v2b --input /tmp/migration-bundle`
      (bundle directory, never `.../bundle.json` — the v1 file form
      silently drops all users/orders; see § Cutover sequence step 3).

## Go / no-go gate (at window start, all must be YES)

1. Every pre-cutover checklist item is checked.
2. The PHP panel is reachable and its MySQL backup from the last hour
   restores cleanly on a scratch host (or the backup's `mysqlcheck`
   passes — record which was done).
3. The bundle tarball the user uploaded matches its `.sha256`
   (§ User-led upload, step 4).
4. `verify.py --bundle-only` on the uploaded bundle exits 0.
5. The Rust panel is up on the frozen migration HEAD with an empty
   production Postgres (or the agreed pre-import state), and the operator
   can log in as admin.
6. No unresolved P1 from rehearsal 2.

If any answer is NO: **no-go**. Postpone, do not improvise. Record the
reason in the cutover log.

## User-led upload step — the user does this himself

The user uploads the bundle; nothing about the upload is automated on
his behalf. These are the exact steps, in order. (The user did them once
in rehearsal 2, so live is a repeat, not a first time.)

**What he uploads:** two files, produced by the exporter packaging step
(Step 2 deliverable — the exporter must produce exactly these names):

```
xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz
xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz.sha256
```

- The `.tar.gz` is the whole v2 bundle directory (`manifest.json` +
  `bundle.json` + `*.jsonl` + `quarantine.jsonl` if any) tarred from
  inside the bundle directory, so paths inside the archive are bare
  filenames, not nested directories.
- The `.sha256` file contains one line, produced by
  `sha256sum xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz`.
- Treat both files as secrets (full-database dump: password hashes,
  `server_token`, gateway keys, SMTP credentials). Mode `0600`.
  Never send them through an unencrypted channel; never post the
  checksum file anywhere public (it is harmless alone, but keep the
  pair together and private).

**Where it goes:** `PANEL_HOST`, directory `BUNDLE_DIR`
(default proposed `/root/xboard-migration` — confirm the exact path at
rehearsal 1; every command below uses `BUNDLE_DIR` so only that one
value changes).

**How he uploads it — pick one:**

Option A — `scp` from his own machine (replace the placeholders):

```bash
scp -p xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz \
       xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz.sha256 \
       PANEL_USER@PANEL_HOST:BUNDLE_DIR/
```

Option B — Baota / panel file manager: upload both files into
`BUNDLE_DIR` through the file manager, then continue at step 3 below.

**Verification he runs on the panel host (exact commands, expected output):**

```bash
cd BUNDLE_DIR

# 1. Checksum — must print "...: OK" for the tarball. Any other output
#    means the upload is corrupt: re-upload, do not continue.
sha256sum -c xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz.sha256

# 2. Archive listing — must show manifest.json, bundle.json and the
#    *.jsonl files, with no directory prefix.
tar -tzf xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz

# 3. Extract into a dedicated directory. The tarball has bare
#    filenames (no directory prefix — the exporter tars from inside
#    the bundle directory), so extract with -C into a fresh dir;
#    a bare `tar -xzf` here would scatter the files across BUNDLE_DIR.
mkdir -p xboard-migration-bundle-YYYYMMDD-HHMM
tar -xzf xboard-migration-bundle-YYYYMMDD-HHMM.tar.gz \
    -C xboard-migration-bundle-YYYYMMDD-HHMM

# 4. Bundle-only verification — must print "Migration verification: PASS".
#    This checks manifest hashes + counts without touching any database.
python3 /path/to/rust-xboard-fork/tools/migrate/verify.py \
  --bundle BUNDLE_DIR/xboard-migration-bundle-YYYYMMDD-HHMM --bundle-only
```

Expected output of step 4: `Migration verification: PASS (N pass, 0 fail,
M skip)` — the exact N/M depend on the bundle; **0 fail is the requirement**.
If it prints FAIL, stop: the bundle is bad (re-export; do not import).

**After the upload:** the user tells the operator "uploaded + verified,
PASS". The operator takes over from § Cutover sequence step 3. The user
does not run the import.

## Backups (before the freeze)

On `PHP_PANEL_HOST` (exact commands pinned at rehearsal 1; shapes below):

```bash
# MySQL dump of the live panel (single transaction, no table locks).
mysqldump --single-transaction --skip-lock-tables <panel_db> \
  > /root/xboard-migration/mysql-pre-cutover-YYYYMMDD-HHMM.sql
```

On `PANEL_HOST` (production Postgres, before any import):

```bash
sudo -u postgres pg_dump -Fc xboard \
  > /root/xboard-migration/pg-pre-cutover-YYYYMMDD-HHMM.dump
```

Verify each backup by restoring it on a scratch host (or at minimum by
`grep -c` row counts + a test load of the schema). Store the bundle
tarball + `.sha256` + both dumps off-host. Keep all three until the
rollback deadline passes; only then decommission the PHP panel.

## Cutover sequence (maintenance window, off-peak)

Times are wall-clock from rehearsal 2; the sequence is the authority,
not the clock.

1. **Announce + freeze (T+0).** Put the PHP panel in maintenance mode
   (Laravel: `php artisan down` inside the panel container — confirm the
   exact command on the live host at rehearsal 1). No new orders, no new
   payments, no ticket replies, no registrations. This is required:
   there is no dual-write and no incremental sync, so anything created
   on the PHP side after the export snapshot is lost unless the window
   is frozen. Confirm the panel shows the maintenance page.
2. **Final export (T+0).** Export a fresh bundle from the frozen panel
   (same exporter, same snapshot semantics as rehearsal). The user
   uploads it per § User-led upload step and verifies it (`--bundle-only`
   PASS). The rehearsal bundle is NOT reused live — the live bundle is
   exported from the frozen panel so it contains the last orders.
3. **Import (operator).** Copy the bundle to the Rust panel host and
   import with the **v2 directory form** — the bundle directory itself,
   NOT `bundle.json` inside it:

   ```bash
   cp -a BUNDLE_DIR/xboard-migration-bundle-YYYYMMDD-HHMM \
     /tmp/migration-bundle
   sudo chown -R xboard:xboard /tmp/migration-bundle
   cd /opt/xboard-rust
   sudo -u xboard ./bin/xboard-cli migrate-from-v2b \
     --input /tmp/migration-bundle
   ```

   **Do NOT pass `--input /tmp/migration-bundle/bundle.json`.**
   That is the v1 single-file form: it reads only `bundle.json`
   (settings + small tables) and exits success while silently
   dropping every user and order that lives in the `*.jsonl` chunk
   files. The CLI now refuses that form on a chunked bundle (R-H3
   guard: `ensure_v1_input_is_not_chunked_bundle` — it errors out
   naming the chunked kinds and the directory form to use), but do
   not rely on the guard: the directory form above is the command.
   Do NOT pass `--overwrite-settings` on the production import
   (production settings are empty; the flag would only matter on a
   re-import, which must not happen live).

   Record the full CLI output. Abort on any import error: the v2
   importer verifies the manifest (SHA-256 per file, counts, min/max
   ids) before the single atomic transaction, so a failed import
   leaves the target unchanged — that is the safe failure. Do NOT
   retry with a hand-edited bundle.
4. **Verify (operator).** Full verification against production Postgres:

   ```bash
   export MIGRATE_VERIFY_DSN='postgresql://<readonly-user>@<host>:5432/xboard'
   python3 /path/to/rust-xboard-fork/tools/migrate/verify.py \
     --bundle BUNDLE_DIR/xboard-migration-bundle-YYYYMMDD-HHMM \
     --verify-credentials --out /root/xboard-migration/cutover-verify.json
   ```

   Must print `Migration verification: PASS` with **0 fail**. Any FAIL
   is an abort: stop, keep the PHP panel in maintenance mode, diagnose
   from the report (it names the kind, the chunk, and the column — never
   row contents). Do not switch traffic with a failing report.
5. **Smoke-test production (operator + user).** The staging smoke suite
   (the staging smoke suite), abbreviated
   to the production-critical subset: admin login; one migrated-user
   login; one subscription pull (a PQ node and a TCP+HTTP node in the
   list); one node heartbeat/config pull; admin order list totals match
   the manifest. If any fails: abort (stay on the PHP panel).
6. **Switch traffic (operator).** Point the reverse proxy at the Rust
   panel (port 7001) using `PROXY_SWITCH` (pinned at rehearsal 1).
   Nodes re-pull config from the new panel — the same `server_token`
   was imported via settings, so node auth does not change (verified in
   rehearsal). Confirm: the panel domain serves the Rust panel, the PHP
   panel is no longer reachable through the proxy, and one node
   successfully pulls config from the new panel.
7. **Bring the PHP panel up read-only (operator).** `php artisan up`,
   then immediately stop its queue workers / schedulers that could
   write (orders, traffic, reminders) — the PHP panel must be
   stopped-but-intact: serving nothing writable, data frozen at the
   export snapshot. Exact stop commands pinned at rehearsal 1. This is
   what makes rollback possible.
8. **Monitor (operator, first hours).** Order creation, payment
   webhooks, node traffic reports, error logs. Check every 30 minutes
   for the first 4 hours, then hourly until the rollback deadline.
   Keep the bundle tarball, the MySQL dump, and the `pg_dump` until the
   deadline passes.

## In-flight orders / payments

- Orders created during the window are impossible by construction
  (maintenance mode, step 1).
- The dangerous case is a payment webhook that arrives **after** the
  export snapshot but **before** DNS cutover, for an order that was
  pending at snapshot time: the gateway will POST to the old notify
  URL. Mitigation (decide per gateway at rehearsal 1, record in
  `GATEWAY_LIST`): either keep the PHP panel's webhook receiver alive
  (read-only-ish) during the window, or point gateway notify URLs at
  the new panel before the snapshot and let the Rust panel hold the
  callbacks for orders it has already imported (pending orders are
  imported). Test one webhook per gateway in staging.
- Unpaid pending orders older than the gateway's expiry simply expire —
  no action needed.

## Rollback

### Decision deadline

**48 hours after cutover** (default; user confirms the exact deadline
before cutover and it is written in the variable block). After the
deadline, rollback is no longer offered — forward-fixing is the only
path. The longer the Rust side runs before rollback is decided, the more
expensive the manual replay gets; decide early.

### Rollback triggers (any one is enough to call it)

- Verification or smoke fails at cutover and cannot be fixed inside the
  window (rollback before traffic is switched — trivial case).
- Payment webhooks failing on the Rust panel after cutover (paid orders
  not opening).
- Node config pull broken for a material share of nodes.
- Logins failing for migrated users at scale.
- Any data-integrity alarm (money sums drifting, orders missing).

### Rollback procedure (traffic revert + manual replay)

1. **Switch traffic back** using `PROXY_SWITCH` in reverse: the proxy
   points at the PHP panel again. The PHP panel was never written to
   after the snapshot, so its data is intact. Confirm the panel domain
   serves the PHP panel.
2. **Stop the Rust panel's writers** (`systemctl stop xboard-api`) so nothing
   more is created on the Rust side while replay is assessed.
3. **List everything created OR changed on the Rust side after
   cutover** (the replay set). Run against production Postgres, with
   `CUTOVER_TS` = the cutover timestamp (unix seconds). Listing only
   `created_at > CUTOVER_TS` misses updates to pre-cutover rows
   (balance top-ups, an order moving to paid, a ticket reply) — every
   table is therefore queried on `created_at OR updated_at`:

   ```sql
   -- New or changed users, orders, tickets, ticket replies and
   -- commission logs after cutover. `updated_at` catches rows that
   -- existed before cutover but changed during the window.
   SELECT id, email, created_at, updated_at FROM v2_user
     WHERE created_at > to_timestamp(<CUTOVER_TS>)
        OR updated_at > to_timestamp(<CUTOVER_TS>) ORDER BY id;
   SELECT id, user_id, trade_no, total_amount, status, created_at, updated_at
     FROM v2_order
     WHERE created_at > to_timestamp(<CUTOVER_TS>)
        OR updated_at > to_timestamp(<CUTOVER_TS>) ORDER BY id;
   SELECT id, user_id, subject, created_at, updated_at FROM v2_ticket
     WHERE created_at > to_timestamp(<CUTOVER_TS>)
        OR updated_at > to_timestamp(<CUTOVER_TS>) ORDER BY id;
   SELECT id, ticket_id, user_id, created_at FROM v2_ticket_message
     WHERE created_at > to_timestamp(<CUTOVER_TS>) ORDER BY id;
   SELECT id, invite_user_id, user_id, trade_no, get_amount, created_at, updated_at
     FROM v2_commission_log
     WHERE created_at > to_timestamp(<CUTOVER_TS>)
        OR updated_at > to_timestamp(<CUTOVER_TS>) ORDER BY id;
   ```

   Export each result to a file; that file is the replay list.
   Caveat, by design: a change made by a code path that does NOT
   bump `updated_at` is invisible to this replay. The known case is
   per-user traffic counters (`u`/`d`, updated by node traffic
   reports) — those are accepted as lost, as before. Any other
   Rust-side write path is expected to maintain `updated_at` (all
   admin/user writes do); if rehearsal finds a path that does not,
   that path is a bug to fix before cutover, not a replay gap to
   accept.
4. **Manual re-entry on the PHP panel.** For each row in the replay
   list, re-create it on the PHP panel by hand (admin UI) or with a
   small script written for the occasion. Priority order: paid orders
   first (money), then users, then tickets, then commission logs.
   Traffic counters (`u`/`d`) for the window are best-effort: re-entry
   restores the order/user; per-user traffic during the window is
   accepted as lost unless the node reports can be re-ingested.
   Size the replay in rehearsal: the rehearsal log must state how many
   rows a 1-hour window would produce, so the user can judge whether a
   48-hour replay is feasible at all.
5. **Tell the users.** Announce the rollback, what was lost (the replay
   window), and what was restored. Users whose passwords were changed
   on the Rust side must reset them on the PHP panel (passwords are
   write-once on import; a Rust-side password change never reaches the
   PHP panel).
6. **Keep the evidence.** Do not delete the Postgres data, the bundle,
   or the dumps until the post-mortem is written. The post-mortem goes
   in the cutover log: what failed, the timeline, and what changes
   before the next attempt.

### Rollback rehearsal

Rehearse the traffic-revert once on staging (flip the staging reverse
proxy back, confirm the PHP panel serves the snapshot data unchanged).
The manual-replay step is rehearsed by listing the replay set for a
staging window — the re-entry itself is only done live, if needed.

## After the deadline passes (success path)

1. Confirm the verify report is still green (re-run it once — data
   created after cutover legitimately diverges from the bundle, so
   expect the users hash check to SKIP/fail on credential columns; use
   the report from cutover time as the gate record, not a fresh run).
   Re-run counts-only checks (row counts per kind must be >= the
   manifest counts, never less).
2. Decommission the PHP panel (stop the container, keep the MySQL dump
   + bundle tarball archived off-host for 90 days).
3. Delete the bundle tarball from the panel host (`shred -u` or
   equivalent — it is a full-database secret).
4. Write the cutover log: window, timings,
   verify report path, smoke results, issues, and the rollback-deadline
   date.
