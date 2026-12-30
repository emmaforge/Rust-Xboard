# Staging seed data (test-only demo data for the staging panel)

The staging server has no real users, orders or traffic, so every page
shows an empty state. This seed fills the database with obviously fake
demo data so each page can be inspected.

## Files

- `generate_seed.py` — the source of truth (deterministic, `random.seed`
  fixed). Re-run it to regenerate `seed.sql` / `cleanup.sql`.
- `seed.sql` — generated. Idempotent: deletes its own previous run first,
  then inserts. Safe to re-run any time.
- `cleanup.sql` — generated. Deletes the seed run again.
- `run-seed.sh` — server-side runner (see below).

## What it seeds

| Data | Amount | Feeds |
| --- | --- | --- |
| Test plans | 3 (`test-plan-basic/standard/flagship`) | Plans page, user plan assignment |
| Test nodes | 3 (`test-node-japan01/singapore02/usa03`, TEST-NET `203.0.113.11-13`) | Node traffic ranking |
| Test users | 20 (`test01..test20@example.com`), incl. 2 banned, 2 expired, 3 online | Users page, dashboard counts |
| Orders | 30 over the last 30 days, all completed | Income trend, today/month income |
| Daily stats (`v2_stat`) | 30 days | Income trend chart + range totals |
| Per-user daily traffic | 20 x 30 days | User traffic ranking (today/yesterday) |
| Per-server daily traffic | 3 x 30 days | Node traffic ranking (today/yesterday) |
| Admin audit logs | 8 | System-log page |
| Login logs | 10 (7 success, 3 failure) | User-login-log page |
| Subscribe pull logs | 17, incl. a 7-IP/24h abuse sample (`test09`) | Anti-sharing page |
| Abuse record | 1 (`test09`, `alert_only`) | Anti-sharing abuse list |

All timestamps are relative to the run time (UTC day boundaries), so a
re-run always covers "the last 30 days ending today". All test users share a random per-run password (legacy md5; re-hashed
to Argon2id on first login), written to `seed-credentials.txt` (0600,
gitignored) by the generator; `SEED_PASSWORD` overrides it. All IPs are TEST-NET documentation addresses with illustrative
regions attached; nothing here is a real address or person.

## Run (on the staging host)

```bash
# files live in /opt/xboard-rust/seed-staging/
SEED_CONFIRM=staging bash /opt/xboard-rust/seed-staging/run-seed.sh        # seed / refresh
SEED_CONFIRM=staging bash /opt/xboard-rust/seed-staging/run-seed.sh clean  # remove the seed
```

`run-seed.sh` requires `SEED_CONFIRM=staging`, refuses production-looking
hostnames/app_urls, regenerates the seed with fresh random
password/tokens, reads `DATABASE_URL` from `/opt/xboard-rust/.env` and
never prints credentials. Cleanup only deletes rows carrying the
`[test data]` remarks marker. No service restart is needed (pure DB rows);
the dashboard snapshot cache is 20s, so wait ~30s before checking
`getStats`.

## Tables that may not exist yet

`v2_user_login_log`, `v2_subscribe_log`, `v2_subscribe_abuse` are built
by other in-flight workers. The seed detects their absence and skips
those sections with a NOTICE (it never creates or alters tables). After
those migrations land and are deployed, re-run the seed to backfill.

## Cleanup

`run-seed.sh clean` (or `psql -f cleanup.sql`) removes every seeded row:
test users/plans/nodes by name prefix, orders by `TEST-` trade numbers,
audit rows by the `request_data.seed` marker, stat rows by user/server
prefix, and the last 35 days of `v2_stat` daily rows (staging-only;
the staging DB holds no real stat rows). The admin account
(`admin@example.com`) is never touched.
