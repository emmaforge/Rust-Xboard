# Migration verification tools

The exporter and verifier use the Python 3 standard library. Run the
exporter on Linux or WSL with IANA time-zone data and POSIX file permissions.
Hashing a plaintext administrator override during export requires the
optional `bcrypt` package. The exporter reads a local MySQL dump. The
verifier needs `psql` for a PostgreSQL comparison. Keep real dumps and
bundles private: they can contain password hashes, tokens, and other
credentials.

## Files

| File | What it is |
|---|---|
| `export_mysql.py` | Converts a local MySQL dump into a v2 migration bundle and validates existing bundles. |
| `verify.py` | Verifies bundle integrity and reconciles the bundle against the target database. |
| `test_verify.py` | `python3 -m unittest test_verify -v` exercises synthetic fixtures, SQLite, and bundles produced by the exporter. |
| `tests/` | `python3 -m unittest discover -s tests -v` runs exporter tests against synthetic MySQL dump fixtures. |
| `make_fixtures.py` | Regenerates `fixtures/good/` (synthetic v2 bundle). |
| `fixtures/good/` | Synthetic bundle: `manifest.json`, `bundle.json`, `users.jsonl`, `orders.jsonl`, `stat_users.jsonl`. All data fake. |
| `manifest.schema.json` | JSON Schema for the v2 manifest — the contract Step 2 (exporter) must emit. |

## Local export and bundle checks

Run from `tools/migrate/` with the synthetic SQL fixtures below. The first
two fixtures provide the users, plans and payment records for the orders.
No database or credentials are needed. Keep the temporary directory only
as long as you need the example bundle.

```bash
local_out=$(mktemp -d)
cat tests/fixtures/v1_kinds.sql tests/fixtures/payments_coupons.sql tests/fixtures/orders.sql > "$local_out/source.sql"
python3 export_mysql.py --dump "$local_out/source.sql" --out "$local_out/bundle" --no-archive
python3 export_mysql.py --validate "$local_out/bundle"
python3 verify.py --bundle "$local_out/bundle" --bundle-only
```

Some synthetic records are deliberately quarantined. The verifier reports
`PASS_WITH_SKIPS` when the bundle checks pass and the target database checks
are skipped.

## Running the verifier

```bash
# 1. Bundle integrity only (no database): manifest hashes + counts.
python3 verify.py --bundle /path/to/bundle-dir --bundle-only

# 2. Full verification against staging/production Postgres.
#    DSN from the environment ONLY -- never on the command line (shell history).
export MIGRATE_VERIFY_DSN='postgresql://<readonly-user>@<host>:5432/xboard'
python3 verify.py --bundle /path/to/bundle-dir

# 3. Against a preloaded SQLite stand-in. The tests create and populate one.
python3 verify.py --bundle fixtures/good --target sqlite --sqlite-db /tmp/t.db

# 4. Include write-once credential columns in the user hash (fresh import only).
python3 verify.py --bundle /path/to/bundle-dir --verify-credentials

# 5. v1 single-file bundle (no manifest): counts + hashes + money, bundle vs target.
python3 verify.py --bundle bundle.json
```

Exit codes: `0` all checks pass, `1` any check fails, `2` usage/environment
error. Use `--out report.json` to write the machine-readable report.

## What it checks

Per kind, the verifier reconciles manifest, bundle and target row counts.
It compares per-chunk SHA-256 over canonical rows from the bundle and
from the target with the **same** canonicalizer (a mismatch localizes to
one chunk; in the exporter manifest shape a chunk is one file from the
top-level `files[]` array); money sums to the exact cent; per-kind tally
reconciliation (`source == exported + quarantined + dropped_retention +
dropped_other + malformed + resumed`, or `latest_run` on a resumed
export); sequences (`setval` state, Postgres only); FK integrity over
the imported FK web; the orphan-plan sentinel (id **0**, "已删除套餐":
row exists, `show=false` + `sell=false`, every listed order points at
it, no other order does, and each missing plan id is genuinely gone --
the sentinel id is a fixed contract constant, never declared by the
exporter, and a manifest declaring any other id fails loudly); hidden
plans (every plan with `show=false` in the bundle still exists and has
`show=false` -- the exporter emits no `hidden_plans` list, so the set is
derived from the bundle); dropped kinds (plugins: target `v2_plugins`
count must equal 0 by the user decision; `v2_log` has no target table);
retention cutoffs, derived from the exporter's `retention` day counts +
`exported_at` where the manifest declares them.

The verifier accounts for rows created by the importer or during
application startup in two cases:

- An order's `plan_id` is compared after applying the importer's remap
  only when the manifest identifies the original missing plan, the
  target order points to plan `0`, and the verifier confirms that the
  original plan is absent and the target placeholder matches the
  importer's generated row. The other order fields still have to match.
  A verified placeholder absent from the bundle counts as one extra
  target plan. The report includes the actual target count.
- If the bundle lacks `secure_path` and `frontend_admin_path`, the
  target can contain one extra `secure_path` row. The key sets must
  otherwise match. Its stored value must be `admin-` followed by 16
  ASCII letters or digits, with SQL `NULL` in both `group` and `type`.
  The report includes the actual target count. All other settings still
  have to match. Settings reconciliation diagnostics omit the values.

## Canonical row hash

Rows sorted by `id` (settings: by `name`). Each row serialized as
a compact UTF-8 JSON array in field order. SQL `NULL` is JSON `null`.
Other values carry a type tag, so a Boolean, an integer and its text
representation remain distinct. PostgreSQL timestamps use Unix seconds.
JSON field values use a compact representation with keys sorted by
character count and then lexicographically. The verifier applies this
order to both the bundle data and the decoded PostgreSQL `jsonb` values.
The verifier computes SHA-256 over the rows with a line feed after each
row. It uses `KIND_SPECS` field order for current exporter bundles and
honors compatible `hash_fields` declarations in older manifests. Current
bundles use per-file `files[]` SHA-256 for file integrity and canonical
row hashes for bundle and target comparison.

Chunk size default 5000 rows. Manifest `hash_fields` entries are
`[field, type]` with type in `int | str | bool | ts | json`. Bundle rows
are **PG-ready (post-transform)** values: the exporter must emit the
values the importer will write (plan `transfer_enable` already in bytes,
server `rate_bps` already an integer, user `last_login_ip` already a
dotted quad, order `period` already normalized). For v1 kinds the
verifier applies the v1 transforms itself (see `transform_v1_row` in
`verify.py`, mirroring the [v1 bundle format](../../docs/migration-bundle.md)) before hashing.

## What the exporter (Step 2) must emit in the manifest

See `manifest.schema.json` (the contract). In short: top-level `files[]`
(one entry per JSONL file: kind, path, rows, SHA-256, min/max id;
`bundle.json` is not listed); per kind `source` / `exported` /
`quarantined` / `dropped_retention` / `dropped_other` / `malformed` /
`resumed` tallies plus `files` (chunked kinds) or `file: "bundle.json"` +
`rows_in_bundle_json` (small kinds) -- all 31 kinds, including empty
ones; per-kind `source_money` (source price sums in integer cents, e.g.
plans `prices.monthly`) + `source_money_unparseable` when the source
could not be parsed; `quarantine` (`count`, `files`, `reasons`);
`dropped_other_rows` (dropped rows listed individually, not just a
total); `orphans` (`orders_missing_plan` with `missing_plan_id`,
`orders_missing_user_quarantined`); `retention` (`stat_months`,
`stat_users_days`, `audit_log_months`, `load_history_hours`,
`mail_log_days`, `overrides_days`) + ISO-8601 `exported_at` +
`retention_cutoffs` (exact cutoff epochs, `null` = keep all for that
kind); `admin_override` (when the admin email/password were overridden:
user id, old/new email, bcrypt cost — never the password); `dropped_tables`
/ `skipped_tables`; `rewrites`; `warnings` / `warning_examples`;
`extra_counts`. The exporter does NOT emit `sentinel_plan` (the sentinel
is the fixed id 0), `hidden_plans`, `dropped`, per-kind `chunk_hashes` /
`hash_fields` / `money_columns`, or a per-kind `sha256` -- those belong
to the Step 4-era manifest shape, which the verifier still tolerates
via normalization but which is no longer the contract. Anything the
manifest omits is SKIPPED, not guessed -- the report says so explicitly.

## Retention rules (grounded in the original source)

Read from the original panel (`app/Console/Commands/ResetLog.php`, run
daily as `reset:log` — `app/Console/Kernel.php:40`):

| Kind | Original behaviour | Bundle rule |
|---|---|---|
| `stat_user` | rows with `record_at < now - 2 months` deleted daily by the original's `reset:log` | **EXCEPTION (user retention policy 2026-12-10): export only the most recent 7 days** of dump data, anchored at the dump's latest `record_at` (`retention.stat_users_days` = 7, `retention_cutoffs.stat_users` = max `record_at` − 7d); older rows are deliberately dropped as retention policy, not lost. **Aggregation (user decision 2026-12-10, option (a))**: retained rows are then folded into one row per `(user_id, server_rate_bps, record_type, record_at)` group, summing `u`/`d` exactly, so the bundle satisfies the `v2_stat_user` unique constraint (the 7-day window alone cannot fix it — duplicates live inside a single day); recorded in manifest `kinds.stat_users.aggregation`, tallies gain a `merged` term |
| `stat_server` | rows with `record_at < now - 2 months` deleted daily | export only the last 2 months; manifest `retention.stat_months` = 2, verifier cutoff = `exported_at` − 2 calendar months (minus a 1h export-duration grace) |
| `admin_audit_log` | rows with `created_at < now - 3 months` deleted daily | export only the last 3 months; manifest `retention.audit_log_months` = 3, cutoff = `exported_at` − 3 calendar months |
| `mail_log` | **never pruned** (no delete anywhere in the original) | export full history (`retention.mail_log_days` = 0) |
| `server_machine_load_history` | the original keeps only ~24h of heartbeat history | export only the last 24 hours by default (`retention.load_history_hours` = 24); `--load-history-days 0` keeps all, `--load-history-days N` keeps N days |

Step 3's groundwork is authoritative if it finds the live panel behaves
differently (e.g. `reset:log` not actually scheduled on the live host, or
a fork patch changed the windows). If Step 3 finds a difference, update
this table and the manifest's `retention` values — do not silently keep
the repo-derived numbers.

## What the SQLite stand-in does and does NOT verify

The stand-in stores timestamps as INTEGER unix seconds, JSON as TEXT,
bools as INTEGER 0/1 — the same values the bundle carries — so it proves
the comparison logic (counts, chunk hashes, money sums, sentinel, hidden
plans, FK checks, dropped kinds) and that tampering is detected. It does
NOT verify: the `psql` adapter SQL, sequence state, TIMESTAMPTZ
conversion, `jsonb` canonicalization, or Postgres-only constraints.
Those checks require a staging PostgreSQL rehearsal. See the
[migration cutover and rollback runbook](../../docs/migration-cutover.md)
for the verification steps and gates to rehearse.

The PostgreSQL and SQLite adapters use the same field specifications.
Confirm the `psql` adapter end to end against the staging import before
relying on it for the cutover gate.

## Credential columns

User `password` / `password_algo` / `password_salt` / `uuid` / `token`
are **excluded** from the default hash: they are write-once on re-import,
so after cutover they legitimately diverge from the bundle (password
changes, token rotation). `--verify-credentials` includes them; it is
only meaningful immediately after a fresh import. The verifier never
prints row contents — failure details name at most a kind, an id, a
column name, and hashes/sums.

## Known limitations (do not paper over)

- The v1 importer is a single transaction with no per-row quarantine;
  the verifier can only compare what the import produced. A failed
  import (whole-transaction abort) leaves nothing to verify — the
  runbook's abort path covers that.
- Users without a legacy id cannot be hash-compared per row (no stable
  key); the verifier SKIPs the users hash check and says so if any
  bundle user lacks an id. A real migration bundle must have 0 such
  users (`users_without_id` in the import summary).
- `created_at`/`updated_at` absent from a bundle row fall back to
  `NOW()` on import, which the verifier cannot predict; those two
  columns are blanked on both sides for such rows. A missing timestamp
  is therefore *not* verified — the exporter must always emit them.
- Plan `prices` money reconciliation is per period (`prices.monthly`
  etc.); a plan whose `prices` map is missing a period sums 0 for it.
- The `coupons.value` sum mixes cents (type 1) and percents (type 2);
  it is a reconciliation signal, not a money total.
- `v2_ticket_message.is_admin` is checked only if the column exists in
  the target (it is a PG-side derivation: `user_id <> ticket.user_id`).
