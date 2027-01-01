# Migration Bundle Format — `migrate-from-v2b`

**Status:** v2 (directory bundle: `manifest.json` + `bundle.json` +
chunked `*.jsonl` files) is the importer:
`xboard-cli migrate-from-v2b --input <bundle-dir>` →
`OpsCliService::migrate_from_v2b_dir` (`crates/core/src/ops_cli.rs`).
The v1 single-file form (`--input <bundle.json>` →
`migrate_from_v2b` / `import_legacy_bundle`) is the legacy
small-tables-only form; passing it a v2 bundle directory's
`bundle.json` is refused by the CLI guard
(`ensure_v1_input_is_not_chunked_bundle`) — see
`docs/migration-cutover.md` for the operator runbook.
v1 keys stay byte-compatible — v2 carries the v1 small tables
unchanged inside `bundle.json`.

> **The bundle is a full-database secret.** It contains password hashes, the
> `server_token`, Telegram bot tokens, SMTP credentials, and payment-gateway keys
> (anything stored as a setting or a payment `config`). Handle it accordingly:
> mode `0600`, encrypt it if it leaves the host, never print row contents, never
> put it in a log, and delete it after a successful import. The importer never
> logs bundle contents; error messages name at most an email address and ids.

## File shape (v1)

One JSON object, all top-level keys optional, unknown keys ignored:

```json
{
  "settings":      { "<lowercased-name>": <any JSON value> },
  "settings_meta": { "<lowercased-name>": { "group": "<str>", "type": "<str>" } },
  "server_groups": [ ... ],
  "plans":         [ ... ],
  "servers":       [ ... ],
  "users":         [ ... ]
}
```

- All timestamps are **unix seconds** (`int`). `0` / `null` / missing means "unknown"
  → `NULL` in PG, except `created_at`/`updated_at` which fall back to `NOW()`
  (groups fall back to `created_at` for `updated_at`).
- All money is **integer cents** in both systems — passthrough, never float.
- User/plan traffic quota (`transfer_enable`) is **bytes**; plan quota in the
  bundle is given in GB and converted (see Plans).
- JSON columns accept a JSON value **or** a JSON-encoded string (legacy
  string-encoded JSON); unparseable strings are kept verbatim as JSON strings
  for the nullable JSONB cells, never dropped.
- Import order inside one transaction: settings → groups → plans → servers
  (two passes: insert with `parent_id = NULL`, then link parents) → users
  (two passes: insert with `invite_user_id`/`parent_id = NULL`, then link).
  After each kind, the sequence is reset with `setval(... MAX(id))`.
- **One atomic transaction**: any error aborts the whole import. There is no
  `--dry-run`, no per-row quarantine, and no partial commit in v1 (quarantine +
  chunked import land with v2).

## Importer contract (applies to all kinds)

- **The bundle is authoritative — but upsert-only, never deletes.**
  Re-importing overwrites every imported column with the bundle value
  (full-column upsert), including explicit `NULL`s. Omitted nullable
  fields reset to `NULL`; omitted `NOT NULL` columns with a default
  reset to that default. **Re-imports must therefore use complete,
  exporter-produced bundles**, never hand-written partial ones.
  Re-import NEVER deletes: a row removed from a later dump stays in
  the target (there is no `DELETE` in the import path). This is a
  known limitation (R-L29), not a bug to fix by adding a delete pass
  — a delete pass on a hand-edited or partial bundle could wipe live
  data. The staging check that catches it: rehearsal 2 always runs
  on a FRESH staging database (never a re-import over a rehearsal-1
  database), and cutover
  imports into an empty production Postgres, so there is nothing
  stale for a re-import to leave behind.
- **Write-once exceptions:** `created_at` (all kinds — set on first insert, so
  a re-import of a bundle that omits it cannot reset it to `NOW()`) and, for
  users, `password`, `password_algo`, `password_salt`, `uuid`, `token` (a
  re-import cannot revert a password change or rotate a live subscription
  token). `updated_at` still follows the bundle on re-import.
- **Idempotency:** re-importing the same bundle is a no-op for identity
  columns; money/counters/flags follow the bundle.
- **Loud failures (no silent drops):** a user whose email (or `telegram_id`)
  already exists under a *different* id aborts the import with an error naming
  the email and both ids. This is the signature of a target previously
  imported by the old id-dropping importer — wipe `v2_user` (and any history
  imported against fresh ids) and re-import. Other unique violations
  (`uuid`, `token`, `telegram_id`, server `(type, code)`) abort the same way;
  run the pre-flight queries first.

## Kinds

### settings

| Bundle | PG (`v2_settings`) | Notes |
|---|---|---|
| `settings[name]` (any JSON) | `value` (text) | Encoded by `SettingService::encode_setting_value`: string verbatim, bool → `"1"`/`"0"`, number → decimal, array/object → compact JSON, null → NULL. Name lowercased. Skipped when the key already exists unless `--overwrite-settings`. |
| `settings_meta[name].group` / `.type` | `"group"` / `"type"` | Applied only for settings actually (re)written by this import. **Nothing reads these columns today** — neither the Rust settings service (name/value only) nor the original PHP `Setting` model/service reference them. Preserved for admin-UI grouping parity and future use. |

Secrets travel in plaintext (`server_token`, `telegram_bot_token`, SMTP
passwords, payment keys stored as settings). See the header warning.

### server_groups — `v2_server_group`

| Field | Notes |
|---|---|
| `id` (required, preserved) | `setval` afterwards. |
| `name` | |
| `created_at`, `updated_at` (unix) | Preserved; `updated_at` falls back to `created_at`. |

### plans — `v2_plan`

| Field | Notes |
|---|---|
| `id` (required, preserved) | `setval` afterwards. |
| `group_id` (required) | Must exist in the bundle (FK). |
| `transfer_enable` | **GB in the bundle → bytes in PG** (`plan_transfer_to_bytes`): value < 1,048,576 is treated as a GB count × 2³⁰; larger values pass through as bytes. (The original's docblock says KB, but every consumer multiplies by 2³⁰; verify one live plan row's magnitude in pre-flight.) |
| `name` | |
| `speed_limit`, `device_limit` | Mbps / max IPs; NULL/0 = unlimited. |
| `show`, `sell`, `renew` | Default `true` when absent. |
| `content` | Nullable text. |
| `sort` | Nullable int. Restored in WS2 step 1 (was dropped). |
| `tags` | JSON array (or JSON string). Restored; was hardcoded `'[]'`. |
| `reset_traffic_method` | NULL = follow system, 0 = 1st of month, 1 = monthly, 2 = never, 3 = Jan 1st, 4 = yearly. Restored (was dropped; a sold-out/reset-cadence plan used to fall back to the system default). |
| `capacity_limit` | NULL = unlimited, <= 0 = sold out. Restored (was dropped; a sold-out plan used to reopen for sale). |
| `month_price` … `reset_price` | Legacy per-period columns (cents) → `prices` map keys `monthly`, `quarterly`, `half_yearly`, `yearly`, `two_yearly`, `three_yearly`, `onetime`, `reset_traffic`. An explicit `prices` map wins per key. |
| `prices` (TEXT JSON, source) | The exporter reads the source `prices` JSON directly (blocker-1 fix, 2026-12-10): yuan-decimal strings parsed with `Decimal` × 100 → **integer cents** (`ROUND_HALF_UP`), new period keys only, null periods omitted. The manifest records the source sums per period (`kinds.plans.source_money`) so the verifier FAILS if a price is lost. |
| `created_at`, `updated_at` (unix) | Preserved; previously both `NOW()`. |

### servers — `v2_server`

| Field | Notes |
|---|---|
| `id` (required, preserved) | `setval` afterwards. |
| `type` (required) | Trimmed + lowercased. |
| `code` | Node addressing key on the PHP side (`ServerService::getServer()` looks a node up by `code` or `id`; the 2025 unification migration sets it to the old per-type table id). Preserved verbatim; empty string → NULL (else two servers of one type with `''` collide on UNIQUE (`type`, `code`)). Restored (was dropped). |
| `parent_id` | Two-pass link; non-self, must exist (dangling → NULL, no error). |
| `machine_id` | Imported only when the machine row already exists in the target (bundle v2 imports machines first). Dangling → `NULL`, counted as `servers_machine_ref_skipped`. Restored (was dropped). |
| `group_ids` | JSON array or JSON string of group ids. |
| `route_ids` | JSON array (or JSON string) of route ids. Restored; was hardcoded `'[]'`. |
| `name` | |
| `rate` (string, e.g. `"1.5"`) | The current server exporter emits `rate`, not `rate_bps`. The importer uses an explicit `rate_bps` if supplied, otherwise `parse_rate_to_bps`: exact integer parsing with four-place half-up rounding (`"1.5"` → `15000`, `"1.23456"` → `12346`, `"-1.5"` → `-15000`). The server import then clamps the result to `0..=1_000_000` and counts clamping. |
| `rate_time_enable`, `rate_time_ranges` | Dynamic rate switch + rules (JSON, nullable). Restored (were dropped). |
| `transfer_enable`, `u`, `d` | Per-node traffic cap / counters, bytes. Restored (were dropped); node stats no longer restart from zero. |
| `host`, `port` (string or number, default `"443"`), `server_port` (int, required) | |
| `tags` | JSON array or JSON string of strings. |
| `excludes`, `ips` | JSON, nullable. **Caveat:** no `excludes`/`ips` column exists on the upstream `v2_server` table at repo HEAD `d826a3b` (the admin request validates them but nothing persists them). Accepted here because the PG columns exist and the Rust admin DTOs carry them — a live panel with these columns (schema drift) or a future upstream column migrates cleanly instead of being dropped. |
| `protocol_settings` | JSONB verbatim (default `{}`). |
| `custom_outbounds`, `custom_routes`, `cert_config` | JSON, nullable. Restored (were dropped). |
| `show` | Default `true` when absent. |
| `enabled` | Absent → `TRUE` (pre-existing default for legacy bundles). **An explicit `false` is now honoured** — previously every imported node was forced enabled. Restored (was forced `TRUE`). |
| `sort` | Nullable int. |
| `created_at`, `updated_at` (unix) | Preserved; `updated_at` previously `NOW()`. |

### users — `v2_user` (the critical kind)

| Field | Notes |
|---|---|
| `id` | **PRESERVED.** Previously silently discarded (fresh BIGSERIAL id assigned), which broke every FK remap for history import. `None`/non-positive = no legacy id → fresh sequence id, counted as `users_without_id` (should be 0 for a real migration; any value here means those users' history rows cannot be FK-remapped). `setval` afterwards. |
| `invite_user_id` | Legacy id of the inviter. Two-pass link (invitee may precede inviter in the file); dangling → NULL. Restored (was dropped — referral chain and future commission attribution were lost). |
| `parent_id` | Legacy id of the parent (sub-account). Two-pass link. **Upstream caveat:** the repo has no `parent_id` column on `v2_user` (the model references it, no migration adds it) — the exporter emits it only when the column exists on the live panel. Restored (was dropped). |
| `telegram_id` | BIGINT, UNIQUE in PG (`uq_v2_user_telegram_id`). Duplicate values abort the import — dedupe in pre-flight. Restored (was dropped — users would have had to re-bind; the bot could not DM them). |
| `email` (required) | Normalized/lowercased (`normalize_email`). Empty email → row quarantined (`empty_email`), counted in `quarantined`, NOT imported. |
| `password` (required) + `password_algo` + `password_salt` | Verbatim. Accepted formats: `md5` / `sha256` (+ salt variants via `password_algo`/`password_salt`), PHP `$2y$` bcrypt, Argon2id; legacy hits transparently re-hash to Argon2id on login. **The exporter must always emit `password_algo`/`password_salt` when set** — a bare md5/sha256 hex hash is otherwise indistinguishable from other formats. Write-once on re-import. |
| `balance`, `commission_balance` | Cents, passthrough. |
| `discount` | Percent 0..=100, nullable. Restored (was dropped — money). |
| `commission_type` | 0 = system, 1 = period, 2 = onetime. Default 0 when absent. Restored. |
| `commission_rate` | Percent 0..=100, nullable (NULL = system default). Restored (was dropped — money). |
| `commission_auto_check` | Default `true` when absent. Restored. |
| `t` | Last traffic-report timestamp, unix → `TIMESTAMPTZ` (`0` → NULL). Restored. |
| `u`, `d`, `transfer_enable` | Bytes, passthrough. |
| `banned`, `is_admin`, `is_staff` | Default `false`. |
| `last_login_at` | Unix → `TIMESTAMPTZ`. Restored. |
| `last_login_ip` | The original stores an INTEGER (`ip2long`); PG stores text. Accepts a dotted-quad string or an integer (converted). No app code reads it today; preserved for audit. Restored. |
| `uuid` | Regenerated v4 if unparseable. Write-once on re-import. |
| `token` | Kept only if exactly 32 hex chars, else regenerated (`random_hex_32`). Write-once on re-import. |
| `group_id`, `plan_id` | Must exist in the bundle when set (FK). |
| `speed_limit`, `device_limit` | Nullable ints. Restored. |
| `online_count` | Default 0. Restored. |
| `last_online_at` | Unix → `TIMESTAMPTZ` (MySQL stores a `TIMESTAMP` here; the exporter normalizes to unix seconds). Restored. |
| `remind_expire`, `remind_traffic` | Default `true` when absent. Restored. |
| `expired_at` | `0`/null → NULL (never expires). |
| `next_reset_at`, `last_reset_at`, `reset_count` | Traffic-reset schedule, unix / count. Imported verbatim — the new panel recomputing them from the plan could otherwise fire the first post-cutover reset at the wrong time (early reset = users lose paid quota early; late reset = free quota). Restored (were dropped). |
| `remarks` | Nullable text. Restored. |
| `created_at`, `updated_at` (unix) | Preserved; `updated_at` previously `NOW()`. Pass-2 invite/parent linking deliberately does **not** bump `updated_at` (the link is part of the import, not a modification). |

## Step 3 kinds — importer contract (v1 extension)

WS2 step 3 adds the remaining entity kinds to the same single-transaction
importer, in dependency order after users: payments → coupons → invite
codes → orders (with the orphan-plan sentinel, then the
`v2_order_payment_attempt` backfill) → commission logs → gift templates →
codes → usages → tickets → messages → notices → knowledge → mail templates
→ subscribe templates → mail logs → stats → stat users → stat servers →
traffic-reset logs → admin audit log → sessions → machine load history.
Routes and machines are imported before plans/servers (servers link them).
Record shapes for these kinds are defined by the `Legacy*Record` structs in
`crates/core/src/ops_cli.rs` until the v2 bundle spec lands; the exporter
must emit exactly those keys.

- **Retention = the original, exactly, with one user-policy
  exception.** No 90d/30d/1y policy: the original's daily `reset:log`
  job deletes per-server stat rows older than 2 calendar months and
  admin-audit rows older than 3
  calendar months, and the machine heartbeat keeps 24h of load history.
  The exception is `stat_users`: by user policy (2026-12-10) only the
  most recent 7 days of dump data are kept, not the original's
  2 calendar months (`stat_servers` keeps the original 2 months)
  — the exporter computes the exact cutoff epochs (at export start,
  except `stat_users`, anchored at the dump's latest `record_at`)
  and records them in the manifest (`retention_cutoffs`); the
  importer and verifier consume those epochs verbatim, so no tool
  can drop a row another kept. Mail logs and the aggregate `v2_stat` are never deleted
  upstream and import in full. `v2_log` rows (pre-2026-03-11) have no
  PG table and are not imported; the exporter reports their count.
  See "Retention — ONE definition (R-M10)" below.
- **Orphan-plan sentinel.** Orders whose plan was deleted on the original
  are remapped to plan id `0` ("已删除套餐", hidden, unsellable,
  unrenewable), created only when at least one orphan order exists; every
  remapped order is listed in the import summary. Unused plans are never
  deleted — a hidden plan (`show = false`) imports hidden and stays hidden.
- **Plugins are skipped entirely** (user decision): no plugin rows are
  imported and no inventory is kept; only the skipped count is reported.
- **Dangling references.** Money/support rows (orders, tickets, commission
  logs, gift usages, invite codes) with a missing NOT NULL FK fail loudly.
  Nullable FKs dangle to NULL and are counted. Derived/operational history
  (stats, reset logs, load history, sessions) with a missing owner is
  skipped and counted.
- **Dedup follows the repo's own migrations.** Duplicate coupon codes: the
  exporter-selected lowest-id row keeps the code; later duplicates get
  `-dup-<id>` with collision probing. This exporter policy is distinct from
  the historical SQL cleanup's newest-row preference; v1 hand-built bundles
  follow the importer implementation rather than this exporter prepass.
  Duplicate `(payment_id, callback_no)`: the EARLIEST row keeps it (m2's
  order rule). Legacy duplicate commission payouts are flagged
  `is_legacy_duplicate = TRUE`, lowest id wins (m7's rule). Re-imports are
  stable: a row that already holds its rewritten value is not rewritten
  again.
- **Derived columns.** `manual_paid` + `callback_no = NULL` for manual
  settlements (m8's rule); `v2_order_payment_attempt` rows backfilled for
  pending/processing orders (m7's SELECT, incl. the currency CASE);
  `v2_ticket_message.is_admin` = message author ≠ ticket owner (the
  original's own rule); `refund_amount` (pre-2026-05-30) maps to
  `surplus_credit`; legacy order/coupon period keys (`month_price`, …)
  normalize to new keys, unknown order periods fail loudly.
- **Machine tokens are write-once** on re-import, like user uuid/token.
  Payment `config` secrets are stored verbatim and never logged.

## Pre-flight queries (run read-only on a replica/dump before exporting)

From ASSESSMENT §5 appendix — the ones that gate this importer:

```sql
SELECT email, COUNT(*) c FROM v2_user GROUP BY email HAVING c > 1;          -- duplicate emails
SELECT telegram_id, COUNT(*) c FROM v2_user WHERE telegram_id IS NOT NULL
  GROUP BY telegram_id HAVING c > 1;                                          -- duplicate telegram ids
SELECT uuid, COUNT(*) c FROM v2_user GROUP BY uuid HAVING c > 1;
SELECT token, COUNT(*) c FROM v2_user GROUP BY token HAVING c > 1;
SELECT COUNT(*) FROM v2_user u LEFT JOIN v2_user i ON i.id = u.invite_user_id
  WHERE u.invite_user_id IS NOT NULL AND i.id IS NULL;                        -- dangling inviters (import as NULL)
SELECT COUNT(*) FROM v2_user WHERE password_algo IS NOT NULL;                 -- legacy-hash rows (exporter must emit algo+salt)
SELECT COUNT(*) FROM v2_plan p LEFT JOIN v2_server_group g ON g.id = p.group_id
  WHERE p.group_id IS NOT NULL AND g.id IS NULL;                             -- dangling plan groups
SELECT type, code, COUNT(*) c FROM v2_server WHERE code IS NOT NULL AND code <> ''
  GROUP BY type, code HAVING c > 1;                                           -- duplicate (type, code)
SHOW COLUMNS FROM v2_user LIKE 'parent_id';                                   -- may not exist upstream
SHOW COLUMNS FROM v2_server LIKE 'excludes';                                  -- may not exist upstream
```

## CLI output

```
🎉 V2Board / Xboard 数据清洗导入完成！
导入系统配置: N 项
配置 group/type 元数据: N 项            (only when > 0)
导入权限分组: N 个
导入订阅套餐: N 个
导入代理节点: N 个
节点 machine_id 悬空（目标库无此机器，已置空）: N 个   (only when > 0)
导入用户账户: N 位
其中保留原用户 ID: N 位；未带 ID（新分配）: N 位
⚠️ 有 N 位用户未保留原 ID，…               (only when > 0)
```

## Known limitations (v1 — fixed in v2 unless noted)

- Single JSON object only; a JSONL file fails to parse (the docstring's
  "JSON/JSONL" claim is wrong for v1). The v1 file is now parsed
  streaming from a `BufReader` (R-L29) instead of being read whole into
  memory; one transaction. Large kinds (stats, mail logs) need v2 chunking.
- **The v1 form refuses a v2 bundle (R-H3).** `--input <bundle-dir>/bundle.json`
  fails loudly: the v1 form reads only `bundle.json` (small tables) and
  would silently drop every user/order in the chunk files. Pass the
  bundle DIRECTORY for v2 bundles; the guard
  (`ensure_v1_input_is_not_chunked_bundle` in `crates/core/src/ops_cli.rs`)
  errors out naming the chunked kinds and the directory form to use.
- No `--dry-run`, no per-row error report, no quarantine: one bad row aborts
  the whole import (except the explicit id/email clash pre-check above).
- `parse_rate_to_bps` negative-input cosmetic bug (see Servers).
- Settings `group`/`type` have no reader on either side (see Settings).
- `v2_user.parent_id` / `v2_server.excludes` / `v2_server.ips` may not exist on
  the live panel (see the per-field caveats); the exporter must probe the live
  schema and omit absent columns.

---

# Bundle format v2 (WS2 step 2 — exporter)

**Status:** implemented in `tools/migrate/export_mysql.py`. Normal export
uses Python 3 standard-library modules; a plaintext administrator password
override additionally requires the optional `bcrypt` package. Run on Linux
or WSL with IANA time-zone data and POSIX file permissions. Test counts and
results are versioned in `docs/review/ops-handoff.md`; the old 36-test count
is historical, not evidence for the current version.
**The v2 importer side (chunked multi-file reader) has landed** (step 3):
`xboard-cli migrate-from-v2b --input <bundle-dir>` reads the manifest and
imports the chunked files (`migrate_from_v2b_dir` in
`crates/core/src/ops_cli.rs`); the v1 single-object shape above stays the
reference for the small tables, which v2 carries unchanged inside
`bundle.json`.

## The exporter (mysqldump + offline transformer)

User decision (FINAL): **no exporter runs inside the live panel container.**
The operator dumps the original MySQL panel database with mysqldump, the
transformer converts the dump locally into the bundle, and the user uploads
the bundle himself at cutover.

```sh
# 1. Dump the original panel DB (operator, on any machine with mysqldump).
#    CREATE TABLE statements are REQUIRED (the parser needs the column
#    lists); --no-create-info dumps are rejected with a clear error.
mysqldump --single-transaction --routines=false --triggers=false \
  --default-character-set=utf8mb4 <panel-db> > panel-dump.sql

# 2. Convert locally (no panel, no network, no credentials needed).
python3 tools/migrate/export_mysql.py --dump panel-dump.sql --out bundle-dir

# 3. Check the output, then upload (see "Upload artifact" below).
python3 tools/migrate/export_mysql.py --validate bundle-dir
```

CLI flags: `--source-tz` (timezone the dump's DATETIME/TIMESTAMP strings
were printed in, default `Asia/Shanghai`), `--chunk-rows` (rows per JSONL
chunk, default 50000), retention OVERRIDE flags `--mail-log-days`,
`--stat-days`, `--audit-log-days`, `--load-history-days` (all default to
the canonical rule — see "Retention — ONE definition (R-M10)"; passing
one overrides its kind(s) only (`--stat-days` covers both stat kinds;
0 = keep all), `--resume <dir>` (in place;
`--out` must be the same directory), `--archive` (default on) /
`--no-archive`, `--validate <bundle-dir>`.

Two passes over the dump: pass 1 collects id sets, dedup maps (first id
wins), per-kind source counts, and schema-drift notes; pass 2 transforms
and writes. The dump is read streaming (never held whole in memory), but
pass 1 holds the id/dedup maps in memory — for a very large panel this is
tens of MB at most (ids + short codes), not the row data.

## Bundle layout (v2)

```
bundle-dir/                      mode 0700
  bundle.json                    small reference tables, one JSON object
  <kind>.000001.jsonl            chunked records, one JSON object per line
  quarantine.000001.jsonl        quarantined rows (same chunking)
  manifest.json                  counts, hashes, warnings, orphans, rewrites
  report.json                    human-readable review document
bundle-dir.tar.gz                mode 0600 (written next to the directory)
bundle-dir.tar.gz.sha256         mode 0600 (`sha256sum -c` format, same dir)
```

The tarball has **bare filenames** (no directory prefix — it is tarred
from inside the bundle directory), so the operator extracts it with
`mkdir <dir> && tar -xzf bundle-dir.tar.gz -C <dir>` (see
`docs/migration-cutover.md` step 3).

`bundle.json` carries exactly the v1 top-level keys, extended with the
remaining small tables: `settings`, `settings_meta`, `server_groups`,
`server_routes`, `server_machines`, `plans`, `servers`, `payments`,
`coupons`, `gift_card_templates`, `invite_codes`, `notices`, `knowledge`,
`mail_templates`, `subscribe_templates`.

Chunked JSONL kinds (filename = the exact `LegacyMigrationBundle` field
name): `users`, `orders`, `commission_logs`, `gift_card_codes`,
`gift_card_usages`, `tickets`, `ticket_messages`, `mail_logs`, `stats`,
`stat_users`, `stat_servers`, `traffic_reset_logs`,
`machine_load_history`, `admin_audit_logs`, `access_tokens`.
`subscribe_logs` / `subscribe_abuse` are **not** chunked kinds and
produce no bundle files: subscribe history is dropped at export by
user decision (see "Not imported, by decision" below); the manifest
still carries both kinds as tallies (`exported 0` / `dropped_other N`).
Empty kinds produce no file (no `mail_logs.000001.jsonl` when there are no
mail logs). Records are canonical JSON: keys sorted, `,`/`:` separators,
UTF-8, one record per line, no trailing blank line.

`quarantine.<seq>.jsonl` rows are `{"kind", "source_id", "reason", "row"}`
where `row` is the raw dump row (MySQL values, Decimal rendered as int/float
— the same form the parser produced, so a re-export of the same dump
fingerprints identically).

### Upload artifact

**The user uploads exactly these at cutover:**

- `bundle-dir.tar.gz` (preferred — a single file), **plus**
  `bundle-dir.tar.gz.sha256` (the checksum sidecar, verified on the
  panel host with `sha256sum -c` before extracting), **or**
- the whole `bundle-dir/` directory, unmodified.

The importer reads `manifest.json` first, then `bundle.json`, then the
`*.jsonl` files in filename order. Never hand-edit a bundle file after
export: the self-check (`--validate`) recomputes every SHA-256 and fails
on any mismatch, and the importer trusts the manifest hashes.

## manifest.json

```json
{
  "bundle_format_version": 2,
  "tool": "export_mysql.py",
  "tool_version": "1.0.0",
  "exported_at": "<UTC ISO-8601>",
  "source": {
    "dump_file": "<basename>", "dump_sha256": "<hex>", "dump_bytes": 0,
    "source_tz": "Asia/Shanghai"
  },
  "retention": {
    "rule": "original ResetLog/heartbeat (calendar months from export start); stat_users: most recent 7 days of dump data (user retention policy 2026-12-10)",
    "stat_months": 2, "stat_users_days": 7, "audit_log_months": 3,
    "load_history_hours": 24, "mail_log_days": 0,
    "overrides_days": {}
  },
  "retention_cutoffs": {
    "stat_users": 0, "stat_servers": 0,
    "admin_audit_logs": 0, "machine_load_history": 0, "mail_logs": null
  },
  "bundle_json_sha256": "<hex: SHA-256 of bundle.json itself>",
  "kinds": {
    "<kind>": {
      "source": 0, "exported": 0, "quarantined": 0,
      "dropped_retention": 0, "dropped_other": 0,
      "malformed": 0, "resumed": 0,
      "files": ["<kind>.000001.jsonl"], "min_id": 0, "max_id": 0,
      "latest_run": { "...same eight tallies..." },
      "source_money": {"prices.monthly": 0},
      "source_money_unparseable": 0
    }
  },
  "dropped_other_rows": {"<kind>": [{"id": 0, "reason": "<reason>"}]},
  "admin_override": {"user_id": 0, "old_email": "<email>",
                     "new_email": "admin@example.com",
                     "password_changed": true, "password_cost": 10,
                     "other_admin_emails": ["<email>"]},
  "files": [
    {"kind": "<kind>", "path": "<kind>.000001.jsonl",
     "rows": 0, "sha256": "<hex>", "min_id": 0, "max_id": 0}
  ],
  "quarantine": {"count": 0, "files": ["quarantine.000001.jsonl"],
                 "reasons": {"<reason>": 0}},
  "warnings": {"<category>": 0}, "warning_examples": {"<category>": "<example>"},
  "extra_counts": {"users_without_id": 0, "user_uuids_regenerated": 0, ...},
  "rewrites": {"coupon_codes": [], "callback_nos": [], "trade_nos": [],
               "user_uuids": [], "user_tokens": []},
  "orphans": {"orders_missing_plan": [{"order_id": 0, "missing_plan_id": 0}],
              "orders_missing_user_quarantined": [0]},
  "dropped_tables": {"v2_log": {"rows": 0, "min_created_at": 0, "max_created_at": 0}},
  "skipped_tables": {"v2_plugins": {"rows": 0}},
  "unmapped_tables": {"v2_custom_thing": 0},
  "schema_notes": ["<table>: columns absent/present vs the v2 expectation"],
  "resumed_from": null
}
```

- Per-kind tallies reconcile on a **fresh** export:
  `source == exported + quarantined + dropped_retention + dropped_other + malformed`
  (`resumed` is 0). `source` is the dump's row count for the table, taken
  from the parser's tuple counts — so malformed rows (value count ≠ column
  list) are still accounted for instead of vanishing silently.
- Small-table kinds (in `bundle.json`) have `"file": "bundle.json"` and
  `"rows_in_bundle_json"` instead of `"files"` / `min_id` / `max_id`.
- `files` lists every JSONL file (quarantine first), each with its SHA-256
  and min/max id (`null` for quarantine rows without an id and for kinds
  whose records carry no id). `bundle.json` itself is not listed in
  `files` (its contents are the small-table kinds) — its SHA-256 is
  `bundle_json_sha256` at the top level instead (R-M6: every manifest
  entry that carries data has a mandatory hash; a missing hash fails
  the gate in the importer, the verifier, and `--validate`, never a
  skip). What the manifest does NOT prove: there is no bundle
  signature or HMAC anywhere — tamper detection is self-consistency
  between the manifest and the files, and a consistent rewrite of
  both passes all gates. What covers it in practice is the chain of
  custody, not cryptography: the bundle is produced by the operator's
  own exporter run, carried as a tarball whose `.sha256` the user
  holds and checks at upload (transport integrity), and never passes
  through an untrusted store. A signed bundle (operator-held HMAC key
  or Ed25519 signature over the manifest) is future work; until then,
  staging rehearsal 2 verifies the exact uploaded tarball, and any
  manifest that omits a hash fails the gate outright.
- On a resumed export, the cumulative top-level numbers mix two dumps and
  do **not** reconcile; `kinds[<kind>].latest_run` holds the new run's own
  tallies, which reconcile as
  `source == exported + quarantined + dropped_retention + dropped_other + malformed + resumed`.
- `resumed_from` is `null` on a fresh export, else
  `{"exported_at": ..., "previous_kinds": {...}}` from the old manifest
  (the old manifest's `exported_at` string and its full `kinds` map).
- **Sentinel plan (id 0) is a fixed contract constant, not a manifest
  declaration.** The exporter never emits a `sentinel_plan` key and never
  ships a plan id 0 (the importer rejects a bundle containing one); the
  importer creates the sentinel ("已删除套餐", hidden, unsellable,
  unrenewable) only when at least one orphan order exists. A manifest
  MAY declare `sentinel_plan` (Step 4-era fixtures do); if it does, the
  id MUST be 0 — the verifier fails loudly on any other declared id.

`report.json` is the same information in review form: a `summary` per kind,
a `review` list (one entry per issue code with a count and a plain-language
detail — orphan orders, users without id, regenerated identities, skipped
plugins, unmapped tables, schema drift, malformed rows, quarantined rows),
the `secrets_notice`, and `upload_instructions`. Read it before cutover;
it is the checklist, not the manifest.

## Chunking and resume contract

- Files roll every `--chunk-rows` records (default 50,000). Filenames are
  `<kind>.000001.jsonl`, `<kind>.000002.jsonl`, … (six-digit sequence).
  A chunk file is written only when it holds at least one row.
- **Resume is in place and id-based.** `--resume <dir>` requires
  `--out` to be the same directory; old chunk files are never rewritten
  or re-hashed — except the subscribe/quarantine cleanup below — new
  rows go to new chunk files continuing the sequence,
  and `bundle.json` kinds are re-emitted wholesale (they are small).
  Cleanup on resume: listed/stray subscribe chunks are deleted
  (subscribe history is never migrated; a file listed under another
  kind is never deleted, whatever its name); subscribe-kind rows are
  stripped from listed quarantine chunks, which are rewritten and
  re-hashed in place (a chunk emptied by the strip is deleted); and
  unlisted `quarantine*.jsonl` files at the bundle root are deleted
  outright with a stderr warning (never counted, never imported —
  adopting them would fabricate accounting). A listed path escaping
  the bundle directory (absolute, `..`, symlink escape) aborts the
  resume loudly instead of being followed; listed paths are
  normalized (`./x` → `x`) so manifest, validator and importer agree.
  Anything else unlisted in the bundle directory (nested, hidden,
  case-variant or suffixed strays, stray directories) is left on disk
  but fails `--validate` loudly and is excluded from the `--archive`
  tarball, which contains only manifest-listed files plus
  `manifest.json`/`bundle.json`/`report.json`.
  A row with id ≤ the old manifest's `max_id` for its kind is skipped
  and counted as `resumed`. Rows without an id (users with no legacy id)
  resume by the SHA-256 fingerprint of their canonical transformed
  record; rows quarantined in the old bundle resume by the fingerprint
  of their raw row, so they are not quarantined twice.
  Resuming against a DIFFERENT dump file prints a loud warning and
  records `resumed_from.dump_sha256_changed: true` — see "Resume is
  not an update mechanism" below.
- **Resume is not an update mechanism.** A row whose values changed in
  the new dump but kept its id is skipped (the old values stand); a row
  deleted from the source between dumps stays in the bundle. The
  recommended final export is a full re-export from a fresh dump; resume
  exists for the rehearsal loop (export, review, re-dump, append the
  delta). Re-running the same resume is idempotent (nothing new is added).
  The staging check that catches a mistaken resume: rehearsal 2 and the
  live cutover always export FRESH from a new snapshot (see
  the staging rehearsal and `docs/migration-cutover.md` step 2) —
  resume is never used for the
  bundle that goes live.
- **Regenerated identities are deterministic.** A duplicate user uuid/token
  is replaced by `uuid5("export-mysql:<kind>:<old>:<row id>")` (uuid form
  for uuid, 32-hex form for token), so repeated exports are byte-identical
  and resume fingerprints stay stable. A uuid4 fallback covers the
  astronomically unlikely derived collision.

## Validation / self-check

Every export ends with a self-check: it recomputes the SHA-256 of every
written file, re-parses every JSONL line, and verifies the per-kind counts
against the files. It runs automatically and prints `self-check: OK`
(hashes + counts verified); a failure aborts with a non-zero exit. The
same check is available standalone: `--validate <bundle-dir>`, which also
detects tampering (appending a line to a chunk file fails with
`sha256 mismatch`). `--validate` does **not** check record shapes against
the importer structs — that is step 3's job when it reads the bundle.

## Transform catalogue (MySQL → Postgres)

The exporter applies these rules to rows. The importer still performs its
own field parsing, validation, reference handling and clamping; verify the
result against the target rather than assuming the exporter replaces those
checks.

| Source | Bundle | Rule |
|---|---|---|
| `int` unix timestamp | `int` unix seconds | Passthrough. `0` / negative → `null` (with a warning for negatives). |
| `DATETIME` / `TIMESTAMP` string (`'2023-11-14 22:13:20'`) | `int` unix seconds | Parsed in `--source-tz` (default `Asia/Shanghai`); a naive string is read as that zone. `'0000-00-00 00:00:00'` → `null` + warning (`zero_date`). |
| `tinyint(1)` | `bool` | `1` → `true`, `0` → `false`. Plain-bool importer fields: a NULL source omits the key (serde default applies). |
| `int` / `bigint` | `int` | Passthrough; fractional `DECIMAL` values are rounded half-up to int with a warning (`as_int`). Non-numeric strings in numeric columns → `0` + warning (e.g. `transfer_used_total`). |
| `DECIMAL` rate (e.g. `1.50`) | `"<decimal>"` **and** `*_bps` int | Both forms are emitted where the struct has both (handling fee `2.5` → `250` bps; multiplier `1.50` → `15000` bps; server rate `1.50` → `15000` bps). `ROUND_HALF_UP`, exact integer math; `*_bps` wins on import. |
| `int` from `ip2long` | `int` | Emitted verbatim (`last_login_ip`); the importer converts to dotted-quad. |
| `VARCHAR` / `TEXT` | `str` | Clipped to the PG limit (`clip_str`, warns `strings_truncated`). Clipping happens **before** dedup, so clipping-created collisions are caught. |
| JSON column (typed array) — **J1** | JSON array | Parse-or-`[]`; a bare JSON number is wrapped (`group_ids = 3` → `[3]`); unparseable → `[]` + warning. |
| JSON column (nullable free-form) — **J2** | JSON value **or** verbatim string | Parse-or-verbatim-string (e.g. payment `config`: `"not json"` stays `"not json"`; the importer keeps unparseable strings as JSON strings, never drops them). |
| JSON column (NOT NULL free-form) — **J3** | JSON value | Parse-or-default (`{}` for objects, `["*"]` for `abilities`). |
| `NULL` | `null` / omitted | `Option` fields: NULL is emitted as `null`. Plain (non-Option) fields: NULL omits the key (serde default) or becomes the documented default (`0` for plain `i64`). |
| Legacy period names | canonical period keys | `month_price` → `monthly`, `quarter_price` → `quarterly`, `half_year_price` → `half_yearly`, `year_price` → `yearly`, `two_year_price` → `two_yearly`, `three_year_price` → `three_yearly`, `onetime_price` → `onetime`, `reset_price` → `reset_traffic` (same map as the original migration `2025_01_13_000000_convert_order_period_fields.php`). An unknown **order** period quarantines the row (`unknown_period` — the importer fails loudly); unknown **coupon** `limit_period` elements are dropped with a warning. |
| `char`/`varchar` charset | UTF-8 JSON | The parser decodes UTF-8 per input line; invalid byte sequences increment `decode_replacements` and the line is parsed with replacement characters. It does not automatically skip the affected row. Use a valid `utf8mb4` dump and review decoding warnings and representative non-ASCII text before import; replacement is potential data alteration. |
| Missing columns (schema drift) | omitted keys | Fields are emitted **only when the source column exists** in the dump (the parser reads the actual `CREATE TABLE` / column list). Absent columns are listed in `manifest.schema_notes` and their values are dropped — e.g. `v2_user.parent_id` and `commission_auto_check` have no upstream migration and may be absent on the live panel. Unmapped columns present in the dump are reported in the same notes, values dropped. |

**Determinism.** Two exports of the same dump are byte-identical for all
data files (same chunking, same canonical JSON, deterministic regenerated
identities); `manifest.json`/`report.json` differ only in `exported_at`.

## v2 kinds — record shapes (new kinds)

Full key lists are the `Legacy*Record` structs in
`crates/core/src/ops_cli.rs` (authoritative); the exporter emits exactly
those keys. The notes below are the per-kind decisions that are not
obvious from the struct alone.

| Kind (bundle file) | Source table | Notable transform decisions |
|---|---|---|
| `payments` (`bundle.json`) | `v2_payment` | `handling_fee_percent` decimal + `*_bps`; `config` is J2 (verbatim on unparseable); empty `uuid` → `null` (importer regenerates); duplicate `uuid` → quarantine. |
| `coupons` (`bundle.json`) | `v2_coupon` | `code` clipped to 64 **before** dedup; duplicates get `-dup-<id>` (first id wins); unknown `type` → quarantine; `limit_plan_ids` J1; `limit_period` unknown elements dropped + warning. |
| `invite_codes` (`bundle.json`) | `v2_invite_code` | Duplicate `code` → quarantine later rows; dangling `user_id` preserved (importer nulls + counts). |
| `orders` (`orders.*.jsonl`) | `v2_order` | `period` normalized (unknown → quarantine); `trade_no` clipped to 36 before dedup, duplicates `-dup-<id>`; `(payment_id, callback_no)` duplicates `-dup-<id>` (first id wins — the pair is the key, not the bare callback); `surplus_order_ids` J1; `refund_amount` (pre-2026-05-30) **and** `surplus_credit` both emitted when present; `manual_paid` + `callback_no = NULL` for manual settlements is the importer's m8 rule, not the exporter's. Dangling `coupon_id`/`payment_id`/`invite_user_id` preserved (importer nulls + counts); dangling `user_id` → quarantine (`dangling_user_id`); dangling `plan_id` → **preserved + flagged** (see Orphan orders). |
| `commission_logs` (`commission_logs.*.jsonl`) | `v2_commission_log` | `multiplier_applied` decimal + `multiplier_bps`; legacy duplicates are **not** deduped by the exporter — the importer flags `is_legacy_duplicate` (m7 ROW_NUMBER rule) and the exporter only warns (`commission_legacy_duplicate`). |
| `gift_card_templates` (`bundle.json`) | `v2_gift_card` | `charge_options` J2; dangling `admin_id` preserved. |
| `gift_card_codes` (`gift_card_codes.*.jsonl`) | `v2_gift_card_code` | Duplicate `code` → quarantine; unknown `status` → quarantine; dangling `user_id` preserved; `metadata` J2. |
| `gift_card_usages` (`gift_card_usages.*.jsonl`) | `v2_gift_card_usage` | Dangling `invite_user_id` preserved; dangling `code_id`/`user_id` → quarantine. |
| `tickets` (`tickets.*.jsonl`) | `v2_ticket` | Unknown `status` → quarantine; dangling `last_reply_user_id` preserved; `level`/`reply_status` passthrough. |
| `ticket_messages` (`ticket_messages.*.jsonl`) | `v2_ticket_message` | `is_admin` is **derived by the importer** (`message.user_id != ticket.user_id`); the exporter does not emit it. Dangling `ticket_id` → quarantine. |
| `notices` (`bundle.json`) | `v2_notice` | `tags` J1; `show` bool; plain text passthrough. |
| `knowledge` (`bundle.json`) | `v2_knowledge` | `tags` J1; `category`/`title`/`body` passthrough. |
| `mail_templates` (`bundle.json`) | `v2_mail_template` | Duplicate `name` → quarantine later rows; `content` passthrough. |
| `subscribe_templates` (`bundle.json`) | `v2_subscribe_template` | Same as mail templates. |
| `mail_logs` (`mail_logs.*.jsonl`) | `v2_mail_log` | Retention: keep all by default (`--mail-log-days 0`; the original never deletes mail logs). |
| `stats` (`stats.*.jsonl`) | `v2_stat` | `record_type` outside `{d, m}` → quarantine (importer fails loudly); `transfer_used_total` non-numeric → `0` + warning. Retention: none — the original never deletes `v2_stat` and the importer imports it in full. |
| `stat_users` (`stat_users.*.jsonl`) | `v2_stat_user` | Unknown `record_type` → quarantine (`unknown_record_type`); case is normalised (`'D'` → `'d'`) before aggregation. Retention: **most recent 7 days of dump data** (user policy 2026-12-10, anchored at the dump's latest `record_at`; exact cutoff in manifest `retention_cutoffs`). **Aggregation (user decision 2026-12-10, option (a))**: retained rows are folded at export into one row per `(user_id, server_rate_bps, record_type, record_at)` group, summing `u`/`d` exactly (min id, created_at min, updated_at max); the fold is recorded in manifest `kinds.stat_users.aggregation` and checked by the verifier (`stat_users.aggregation`); tallies reconcile with the new `merged` term. |
| `stat_servers` (`stat_servers.*.jsonl`) | `v2_stat_server` | Unknown `record_type` → quarantine (`unknown_record_type`); case is normalised (`'D'` → `'d'`) before the check, like stat_users; no aggregation. Retention: 2 calendar months (original `reset:log`; exact cutoff in manifest `retention_cutoffs`). |
| `traffic_reset_logs` (`traffic_reset_logs.*.jsonl`) | `v2_traffic_reset_log` | `reset_time` DATETIME → unix (missing → quarantine `missing_reset_time`); `metadata` J2. |
| `machine_load_history` (`machine_load_history.*.jsonl`) | `v2_machine_load_history` | `cpu` is the agent's gopsutil percent (0–100, multi-core totals can exceed 100); both `cpu` (float percent) and `cpu_bps` (percent×100, clamped 0..10000 + warning) are emitted — `cpu_bps` wins on import. Retention: 24h (heartbeat rule, applied by exporter and importer alike from the manifest cutoffs). |
| `admin_audit_logs` (`admin_audit_logs.*.jsonl`) | `v2_admin_audit_log` | Retention: 3 calendar months (original `reset:log`; exact cutoff in manifest `retention_cutoffs`). Dangling `admin_id` preserved. |
| `access_tokens` (`access_tokens.*.jsonl`) | `personal_access_tokens` | Non-user `tokenable_type` rows are dropped as policy (`dropped_other`), not quarantined — both spellings of the user type are accepted (`App\Models\User` and the mysqldump-stripped `AppModelsUser`; the bundle always carries the canonical backslashed form). Duplicate `token` → quarantine later rows; `abilities` J3 (default `["*"]`). |
| `subscribe_logs` (no bundle file) | `v2_subscribe_log` | **Dropped at export by user decision** (no subscribe history migrates): every row is counted as `dropped_other` with reason `user_decision_no_subscribe_history`; no file is emitted and there is no importer kind or follow-up. |
| `subscribe_abuse` (no bundle file) | `v2_subscribe_abuse` | **Dropped at export by user decision**, same as `subscribe_logs`: counted as `dropped_other` (`user_decision_no_subscribe_history`), no file emitted, no importer kind or follow-up. |
| `server_routes` (`bundle.json`) | `v2_server_route` | `match` J2; duplicate `name` → quarantine. |
| `server_machines` (`bundle.json`) | `v2_server_machine` | `node` JSON passthrough; duplicate `token` → quarantine (machine tokens are write-once on re-import, like user uuid/token). |

**Not imported, by decision or by absence of a target:**

- `v2_log` (pre-2026-03-11 rows): **dropped**, count + min/max `created_at` in `manifest.dropped_tables`. No PG table exists.
- `failed_jobs` (transient queue state) and `migrations` (Laravel bookkeeping): **dropped**, row counts in `manifest.dropped_tables`. No PG equivalent.
- `v2_plugins`: **skipped entirely** (user decision — no plugin data imported, native or external). Count in `manifest.skipped_tables`.
- Subscribe history (`v2_subscribe_log` / `v2_subscribe_abuse`): **dropped at export by user decision** — no bundle files, no importer kind, no follow-up planned. Rows are tallied in the manifest as `exported 0` / `dropped_other N` (reason `user_decision_no_subscribe_history`).
- Legacy per-type server tables (`v2_server_hysteria`, `v2_server_shadowsocks`, `v2_server_trojan`, `v2_server_vless`, `v2_server_vmess`): counted only, in `manifest.dropped_tables` as applicable; their data lives in the unified `v2_server` table.
- Unknown `v2_*` tables: warned in `manifest.unmapped_tables` (table → row count), rows skipped.
- Malformed rows (value count ≠ column list, e.g. a truncated dump): skipped, counted as `malformed`, warning `row_shape_mismatch`. The exporter never guesses column alignment.

## Hidden plans, quarantine, dedup, orphans (v2)

- **Hidden plans are preserved exactly.** `show` / `sell` / `renew` /
  `capacity_limit` are emitted as stored; a hidden plan (`show = false`)
  is never dropped and never un-hidden. Unused plans are not deleted.
  Only a **genuinely missing** plan (an order pointing at a plan id with
  no `v2_plan` row) goes to the sentinel — and that is the importer's
  job, not the exporter's.
- **Quarantine policy.** The exporter quarantines only rows that would
  **abort the import**: a required FK with no importer skip path
  (dangling user/ticket/code/template/group), a duplicate on a UNIQUE
  column the importer cannot rewrite (email, telegram_id, uuid, token,
  gift code, invite code, payment uuid, template name, machine token,
  PAT token, server `(type, code)`), an unknown enum the importer fails
  loudly on (order type/period, coupon type, gift-code status, ticket
  status, stat `record_type`), or a missing required id/name. Nullable
  FKs the importer nulls-and-counts are **preserved verbatim** (order
  coupon/payment/invite refs, gift-code `user_id`, gift-usage
  `invite_user_id`, ticket `last_reply_user_id`, server
  `parent_id`/`machine_id`, user invite/`parent_id`, gift-template
  `admin_id`, audit `admin_id`). The exporter nulls a dangling user
  `group_id`/`plan_id` itself; the importer also nulls and counts dangling
  user group/plan references defensively.
  A plan whose `group_id` dangles is quarantined (the struct's
  `group_id` is a plain `i64`, so there is no null path).
- **Dedup (m2 `-dup-<id>` rule, first id wins, probing `-dup-<id>-<seq>`).**
  Duplicate coupon codes, `trade_no`, `(payment_id, callback_no)`.
  Length-clip is applied **before** dedup (coupon 64, trade_no 36,
  callback 255) so clipping-created collisions are also caught.
  Duplicate emails / telegram_ids → quarantine the later rows
  (case-insensitive email). Duplicate uuid/token → regenerate a fresh
  value (deterministic uuid5, see above) and record it in
  `manifest.rewrites` — affected users must re-issue their subscription
  links. Duplicate `(type, code)`, gift codes, invite codes, payment
  uuid, template names, machine tokens, PAT tokens → quarantine later
  rows. Commission legacy duplicates: importer flags
  `is_legacy_duplicate` (m7); exporter only warns.
- **Orphan orders.** An order whose `plan_id` has no `v2_plan` row is
  preserved verbatim and listed in
  `manifest.orphans.orders_missing_plan` (`[{order_id, missing_plan_id}]`);
  the importer remaps it to the sentinel plan id `0` ("已删除套餐").
  An order whose `user_id` has no `v2_user` row is quarantined and
  listed in `manifest.orphans.orders_missing_user_quarantined`.

## Retention — ONE definition (R-M10)

The original panel's own pruning, exactly — verified against the
original source (`~/workspace/xboard-src-full/repo`):

| Kind | Rule (original source) |
|---|---|
| mail logs | Keep all — the original never deletes mail logs (no deletion anywhere in the repo). |
| stats (`v2_stat`, aggregate) | Keep all — `ResetLog` never touches it. |
| stat users | **Most recent 7 days of dump data** — EXCEPTION (user retention policy 2026-12-10): the original's `ResetLog` would keep 2 calendar months, but the user decided "只留最近一周的"; the cutoff is anchored at the dump's latest `record_at`, not at export time. Older rows are deliberately dropped as retention policy, not lost. |
| stat servers | 2 calendar months — `ResetLog.php:44-45`: `StatUser`/`StatServer::where('record_at', '<', strtotime('-2 month', time()))->delete()`, run daily as `reset:log` (`Kernel.php:40`). |
| admin audit logs | 3 calendar months — `ResetLog.php:46`: `AdminAuditLog::where('created_at', '<', strtotime('-3 month', time()))->delete()`. |
| machine load history | 24h — the heartbeat controller (`MachineController.php:109-114`): `->where('recorded_at', '<', now()->subDay()->timestamp)->delete()` on ~5% of requests. |
| traffic-reset logs | Keep all — never deleted upstream. |

**One definition, one record.** The exporter computes the exact
cutoff epoch per kind — at export start, except `stat_users`, whose
cutoff is finalized after pass 1 anchored at the dump's latest
`record_at` — and writes it into the manifest as
`retention_cutoffs` (`{kind: unix seconds | null}`, `null` = keep
all); the importer
(`retention_cutoff` in `crates/core/src/ops_cli.rs`) and the verifier
(`Verifier._retention_cutoffs`) consume those epochs verbatim and never
recompute them from a different anchor — so the importer can never drop
a row the exporter kept, however many days pass between export and
import. Manifests without explicit cutoffs (old bundles, Step 4 shape)
derive them from `exported_at` with the same calendar-month rule; only
the manifest-less v1 path falls back to import time.

Calendar months are day-clamped, matching `sub_calendar_months`
in the importer (`crates/core/src/ops_cli.rs`) (2026-03-31 minus 2 months is
2026-01-31) — NOT day counts. (PHP's `strtotime('-N month')` overflows
at month ends, e.g. Mar 31 − 1 month → Mar 3; clamping keeps MORE rows,
which is the safe direction: a row the original would have deleted is
imported, never the reverse.) The manifest's human-readable `retention`
block records the effective rule (`stat_months`, `stat_users_days`,
`audit_log_months`, `load_history_hours`, `mail_log_days`, plus
`overrides_days` when a flag was passed); the machine-readable truth is
`retention_cutoffs`.

The `--*-days` flags (`--stat-days`, `--audit-log-days`,
`--load-history-days`, `--mail-log-days`) are explicit operator
OVERRIDES (0 = keep all) for panels where `ResetLog` never ran — when
one is passed, the affected kind's cutoff is that many days back
instead (from export start; `--stat-days` covers both stat kinds,
with `stat_users` counted back from the dump's latest `record_at`),
and the override is recorded in the manifest so all three tools still
agree. On a resumed export the merged manifest declares the more
permissive cutoff per kind (the older epoch; an explicit keep-all
`null` from either run beats any epoch), because the old run filtered
with its own anchor (export start, or the dump's latest `record_at`
for `stat_users`) and the manifest must describe what the bundle
actually contains. A tighter new-run flag still
filters the new run's rows, but tightening the declared retention
requires a fresh export, not a resume.

`0` means "keep all" for every flag. Cutoffs are computed at export
time against the row's timestamp field (`created_at` for mail/audit,
`record_at` for stats, `recorded_at` for load history). Dropped rows
count as `dropped_retention`.

## Secrets handling (v2 — exporter side)

The header warning applies in full. Concretely for the exporter:

- The bundle directory is created mode `0700`; every file inside is mode
  `0600`; the `.tar.gz` is mode `0600`.
- The dump file itself is also a secret (same hashes/tokens/secrets):
  keep it on the same host, same modes, delete it after a successful
  import. Never commit a real dump or bundle. `.tmp/` and a few known
  secret paths are ignored, but arbitrary dump/bundle names are not;
  `.gitignore` is not a confidentiality boundary. Use a private location
  outside the source tree and review the staged file list before commit.
- `report.json` / `manifest.json` contain no secret values (only counts,
  ids, and rewritten-value audit trails for uuid/token/code rewrites —
  the *new* values are listed there so the operator can tell affected
  users; treat the manifest as sensitive too, not as a public log).
- **Admin override** (`--override-admin-email` / `--override-admin-password`,
  user requirement 2026-12-10): the primary admin user's email is
  replaced with the staging admin email and its password with a bcrypt
  cost-10 hash, so the operator can log in after import. The plaintext
  password is hashed immediately and never written to any file, log, or
  report; only the hash is stored (in the bundle's `users.jsonl`). The
  override is recorded in `manifest.admin_override` (emails only) and
  the verifier checks the bundle admin's email and password format.
  Prefer passing the password via the `MIGRATE_ADMIN_PASSWORD`
  environment variable so it never appears on a command line or in
  shell history.
- The exporter never prints row contents; `--validate` prints only
  counts and hashes.

## What v2 does NOT do (UNVERIFIED — needs staging)

- Historical real-dump dry-runs (2026-12-10, 2026-05-22 snapshot) ran
  the exporter with default and keep-all passes and passed bundle-only
  checks. Current local evidence additionally includes isolated PostgreSQL
  importer tests and a PostgreSQL 14 adapter/backup rehearsal using
  synthetic data; see the versioned review records. These do not prove a
  real-panel end-to-end production migration. A staging run must still confirm
  the per-kind counts against the live panel (`SELECT COUNT(*)` per
  table), confirm the schema-drift notes are empty or understood,
  and confirm the quarantine list is reviewed row by row.
- The v2 chunked reader on the importer side is built (WS2 step 2b,
  `OpsCliService::migrate_from_v2b_dir` / `load_v2_bundle_dir` in
  `crates/core/src/ops_cli.rs`): `xboard-cli migrate-from-v2b --input
  <bundle-dir>` verifies `manifest.json` (SHA-256 per file, per-file and
  per-kind counts, min/max ids) before the single-transaction import,
  merges the chunked JSONL records into the existing per-kind import
  paths in dependency order, reports quarantine rows without importing
  them, and re-imports converge via the bundle-authoritative upserts
  (no chunk-skipping on re-import). A `.tar.gz` must be extracted by
  the operator first. **Manifest shape (updated 2026-12-10):** both
  the importer reader AND the Step 4 verifier (`tools/migrate/
  verify.py`) accept BOTH the exporter's real manifest shape
  (top-level `files[]`, per-kind `exported`/`files`,
  `quarantine.{count,files}`, `orphans.orders_missing_plan`) AND
  the Step 4 schema shape (`manifest.schema.json`: per-kind
  `file`/`count`/`sha256`, `orphan_plan_orders`, `sentinel_plan`).
  The 2026-12-07 warning that the verifier "accepts ONLY the schema
  shape and fails on a real exporter bundle" is stale — the verifier
  normalizes both shapes (`normalize_manifest`, `load_bundle`) and
  real-dump dry-runs pass `--bundle-only`. Retention cutoffs: the
  verifier consumes the exporter's explicit `retention_cutoffs` verbatim;
  compatibility manifests without them use the implemented calendar-month
  or explicit day/hour rules anchored at `exported_at`, with the documented
  fallback grace. Review the effective report, not only the human-readable
  retention block.
- `excludes` / `ips` on servers and `parent_id` on users may not exist
  on the live panel (see v1 caveats); the exporter omits absent columns
  and reports them — the staging run is where that is confirmed, not
  assumed.
