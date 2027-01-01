#!/usr/bin/env python3
"""Migration verifier: bundle manifest <-> target Postgres reconciliation.

Compares a migration bundle (v1 single-file `bundle.json`, or v2 bundle
directory with `manifest.json` + `bundle.json` + `*.jsonl`) against the
Postgres target after import, and prints a pass/fail report.

MANIFEST CONTRACT (WS2 Step 2c): the exporter's v2 manifest shape is the
contract -- see `docs/migration-bundle.md` (v2 section) and
`manifest.schema.json`. In short: top-level `files[]` (one entry per JSONL
file, with per-file rows/SHA-256/min/max id), per-kind `exported` counts
plus `files` (or `file: "bundle.json"` + `rows_in_bundle_json` for small
kinds), `quarantine: {count, files, reasons}`,
`orphans.orders_missing_plan: [{order_id, missing_plan_id}]`,
`retention_cutoffs` (exact per-kind retention epochs, anchored at export
start except `stat_users`, anchored at the dump's latest `record_at`)
and `bundle_json_sha256` (the small-table file's own hash — it is
not listed in `files[]`). The exporter does NOT declare `sentinel_plan`:
the sentinel is the fixed contract constant id 0 ("已删除套餐"), created
by the importer only when orphan orders exist; a manifest that declares
a `sentinel_plan` with any other id FAILS loudly. The exporter also emits
no `hidden_plans` list -- hidden plans are derived from the bundle's own
plans with `show = false`. Step 4-era manifests (per-kind `file`/`count`/
`sha256`/`chunk_hashes`, `orphan_plan_orders`, `retention_cutoffs`,
`hidden_plans`, `dropped`) are still accepted via normalization in
`load_bundle` and reported as shape `step4-schema`; they are tolerated,
not the contract.

Checks, per entity kind:
  1. Manifest integrity -- every file listed in the manifest exists and its
     SHA-256 matches; every kind's declared count matches the rows in the
     bundle files; every declared chunk hash matches a recomputation from
     the bundle rows.
  2. Row counts -- manifest count == bundle rows == target `COUNT(*)`.
  3. Hash reconciliation -- per-chunk SHA-256 of a canonical row
     serialization, recomputed from the bundle rows and from the target
     rows with the SAME canonicalizer. A mismatch localizes to one chunk.
  4. Money sums -- exact integer-cent equality, bundle vs target, for every
     declared money column (orders, users, commission logs, ...). One cent
     of drift fails the gate.
  5. Orphan-plan sentinel -- every order the manifest lists as remapped to
     the "已删除套餐" sentinel plan actually points at it, the sentinel row
     exists and is not sellable/visible, and no other order points at it.
  6. Hidden plans -- every plan the manifest lists as hidden-by-decision
     still exists in the target and is hidden (`show = false`); none was
     deleted.
  7. Sequences -- target sequence value >= MAX(id) per kind (Postgres only).
  8. FK integrity -- zero dangling references on the imported FK web.
  9. Retention -- where the manifest declares cutoffs, no retained row is
     older than the cutoff (stat 2 calendar months / audit 3 calendar
     months per the original `reset:log`, load history 24h per the
     heartbeat; mail logs and the aggregate `v2_stat` are unpruned in
     the original).
 10. Dropped kinds -- kinds the manifest records as dropped (plugins: user
     decision, drop entirely) have the expected target row count (0 unless
     a pre-existing baseline is declared).

Usage:
    MIGRATE_VERIFY_DSN='postgresql://<readonly-user>@<host>:5432/xboard' \\
        python3 verify.py --bundle /path/to/bundle-dir [--bundle-only]
    python3 verify.py --bundle fixtures/good --target sqlite --sqlite-db /tmp/t.db

The DSN comes ONLY from the environment (`MIGRATE_VERIFY_DSN`); it is never
printed, logged, or written to the report. Prefer a read-only Postgres role
and a passwordless DSN with `.pgpass`. The Postgres adapter shells out to
`psql` (override with `MIGRATE_VERIFY_PSQL`); if no Postgres is available,
use `--target sqlite` with a SQLite stand-in database -- see README.md for
exactly what that does and does NOT verify.

Exit codes: 0 = all checks pass; 1 = any check fails; 2 = usage/environment
error (missing bundle, missing DSN for the psql target, unreadable manifest).

Python 3 stdlib only. Never prints row contents: failure details name at
most a kind, an id, a column name, and hashes/sums -- never passwords,
tokens, uuids, gateway config, or email bodies.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
import re
import sqlite3
import subprocess
import sys
import unicodedata
from pathlib import Path

NULL_SENTINEL = "\\N"
CHUNK_SIZE_DEFAULT = 5000

# Orphan-plan sentinel: fixed contract constant (Step 3 importer,
# `ORPHAN_PLAN_SENTINEL_ID` in crates/core/src/ops_cli.rs; spec
# docs/migration-bundle.md). The exporter never emits a plan id 0 and
# never declares `sentinel_plan` in the manifest; the importer creates
# the row (id 0, "已删除套餐", hidden, unsellable, unrenewable) only when
# at least one orphan order exists. A manifest that declares a different
# sentinel id is a contract violation and fails loudly.
SENTINEL_PLAN_ID = 0
SENTINEL_PLAN_NAME = "已删除套餐"
# Fixed fields in the Rust importer's v2_plan INSERT. The timestamps are
# supplied by PostgreSQL, so their exact values are not known to the bundle.
SENTINEL_PLAN_FIELDS = {
    "id": SENTINEL_PLAN_ID, "name": SENTINEL_PLAN_NAME, "group_id": None,
    "transfer_enable": 0, "prices": {}, "show": False, "sell": False,
    "renew": False, "content": "该套餐在原面板已删除；此为迁移占位套餐，不可售卖、不可见。",
    "tags": [], "speed_limit": None, "device_limit": None, "sort": None,
    "reset_traffic_method": None, "capacity_limit": None,
}
ADMIN_PATH_KEYS = {"secure_path", "frontend_admin_path"}
GENERATED_SECURE_PATH = re.compile(r"admin-[A-Za-z0-9]{16}")

# Retention grace (seconds). The exporter computes its retention cutoffs
# at export start (`ctx.now`; `stat_users` excepted — dump-anchored
# after pass 1) and records the exact epochs in the
# manifest (`retention_cutoffs`) — those are consumed verbatim, no grace.
# The grace applies ONLY to the derived path (a manifest without explicit
# cutoffs): the derivation anchors at `exported_at` (end of export), so
# a derived cutoff is up to the export duration later than the exporter's.
# A retained row whose timestamp falls in that window was legitimately
# kept. The grace covers exports up to one hour; the check still catches
# any gross retention violation (rows days/months past the cutoff), which
# is what it exists for.
RETENTION_GRACE_SECONDS = 3600

# ---------------------------------------------------------------------------
# Canonicalization (ONE function used for bundle rows and target rows alike)
# ---------------------------------------------------------------------------


def canon_json(value):
    """Canonical JSON: compact separators, keys ordered the way Postgres
    jsonb orders them (shorter keys first, then bytewise) so a bundle-side
    dump and a Postgres-side `::text` re-parse produce identical strings."""
    if isinstance(value, dict):
        items = sorted(value.items(), key=lambda kv: (len(str(kv[0])), str(kv[0])))
        inner = ",".join(
            json.dumps(str(k), ensure_ascii=False) + ":" + canon_json(v)
            for k, v in items
        )
        return "{" + inner + "}"
    if isinstance(value, (list, tuple)):
        return "[" + ",".join(canon_json(v) for v in value) + "]"
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def canon_value(value):
    """One value -> canonical string. NULL is the sentinel; bools are 1/0;
    JSON values are canonically dumped; everything else is plain text."""
    if value is None:
        return NULL_SENTINEL
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, (dict, list)):
        return canon_json(value)
    if isinstance(value, (bytes, bytearray)):
        return bytes(value).hex()
    return str(value)


def canon_row(row: dict, fields) -> str:
    """Canonical row string: a JSON array of typed values, in declared
    field order. `fields` is a list of (bundle_field, pg_column, type);
    the row dict is keyed by bundle field for bundle rows and by pg
    column for target rows -- the adapter normalizes target rows to
    bundle-field keys first.

    D-M41: the old `a|b|c` join with a `\\N` NULL sentinel was
    ambiguous -- a field containing `|`, a newline, or the literal
    text `\\N` could make two different rows hash identically
    (false-pass). JSON encoding is length-safe and type-tagged, so
    NULL, the string "\\N", 1, "1" and True all differ."""
    values = []
    for name, _col, _typ in fields:
        v = row.get(name)
        if v is None:
            values.append(None)
        elif isinstance(v, bool):
            values.append(["bool", v])
        elif isinstance(v, (dict, list)):
            values.append(["json", canon_json(v)])
        elif isinstance(v, (bytes, bytearray)):
            values.append(["bytes", bytes(v).hex()])
        elif isinstance(v, int):
            values.append(["int", v])
        elif isinstance(v, float):
            values.append(["float", repr(v)])
        else:
            values.append(["str", str(v)])
    return json.dumps(values, ensure_ascii=False, separators=(",", ":"))


def chunk_hash(rows, fields) -> str:
    h = hashlib.sha256()
    for row in rows:
        h.update(canon_row(row, fields).encode("utf-8"))
        h.update(b"\n")
    return h.hexdigest()


# ---------------------------------------------------------------------------
# Kind specs. fields = [(bundle_field, pg_column, type)].
# type: int | str | bool | ts (unix epoch seconds) | json.
# Bundle field == PG column for v2 kinds (the transformer emits PG-ready
# values). v1 kinds go through transform_v1_row() first (see below).
# money = [(bundle_field, pg_expression)] -- pg_expression is used verbatim
#   in the Postgres SUM; the sqlite adapter translates the dotted JSON
#   path form `prices.monthly` to json_extract().
# ---------------------------------------------------------------------------

def _f(*names_types):
    return [(n, n, t) for n, t in names_types]


KIND_SPECS = {
    # --- v1 kinds (single-file bundle.json) ---
    "settings": {
        "table": "v2_settings", "bundle_key": "settings", "id_col": "name",
        "sequence": None,
        "fields": _f(("name", "str"), ("value", "str"),
                     ("group", "str"), ("type", "str")),
        "money": [],
    },
    "server_groups": {
        "table": "v2_server_group", "bundle_key": "server_groups",
        "id_col": "id", "sequence": "v2_server_group_id_seq",
        "fields": _f(("id", "int"), ("name", "str"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "plans": {
        "table": "v2_plan", "bundle_key": "plans", "id_col": "id",
        "sequence": "v2_plan_id_seq",
        "fields": _f(("id", "int"), ("group_id", "int"),
                     ("transfer_enable", "int"), ("name", "str"),
                     ("prices", "json"), ("sell", "bool"),
                     ("speed_limit", "int"), ("device_limit", "int"),
                     ("show", "bool"), ("sort", "int"), ("renew", "bool"),
                     ("content", "str"), ("tags", "json"),
                     ("reset_traffic_method", "int"), ("capacity_limit", "int"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        # prices is a period -> cents map; each period is reconciled separately.
        "money": [("prices.monthly", "monthly"), ("prices.quarterly", "quarterly"),
                  ("prices.half_yearly", "half_yearly"), ("prices.yearly", "yearly"),
                  ("prices.two_yearly", "two_yearly"),
                  ("prices.three_yearly", "three_yearly"),
                  ("prices.onetime", "onetime"),
                  ("prices.reset_traffic", "reset_traffic")],
    },
    "servers": {
        "table": "v2_server", "bundle_key": "servers", "id_col": "id",
        "sequence": "v2_server_id_seq",
        "fields": _f(("id", "int"), ("type", "str"), ("code", "str"),
                     ("parent_id", "int"), ("machine_id", "int"),
                     ("group_ids", "json"), ("route_ids", "json"),
                     ("name", "str"), ("rate_bps", "int"),
                     ("rate_time_enable", "bool"), ("rate_time_ranges", "json"),
                     ("transfer_enable", "int"), ("u", "int"), ("d", "int"),
                     ("tags", "json"), ("excludes", "json"), ("ips", "json"),
                     ("host", "str"), ("port", "str"), ("server_port", "int"),
                     ("protocol_settings", "json"), ("custom_outbounds", "json"),
                     ("custom_routes", "json"), ("cert_config", "json"),
                     ("show", "bool"), ("enabled", "bool"), ("sort", "int"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "users": {
        "table": "v2_user", "bundle_key": "users", "id_col": "id",
        "sequence": "v2_user_id_seq",
        # Write-once identity columns (password/password_algo/password_salt/
        # uuid/token) are NOT in the default hash list: after cutover they
        # legitimately diverge from the bundle (password changes, token
        # rotation). Pass --verify-credentials to include them, only valid
        # immediately after a fresh import. See README.md.
        "fields": _f(("id", "int"), ("invite_user_id", "int"),
                     ("parent_id", "int"), ("telegram_id", "int"),
                     ("email", "str"), ("balance", "int"),
                     ("commission_balance", "int"), ("discount", "int"),
                     ("commission_type", "int"), ("commission_rate", "int"),
                     ("commission_auto_check", "bool"), ("t", "ts"),
                     ("u", "int"), ("d", "int"), ("transfer_enable", "int"),
                     ("banned", "bool"), ("is_admin", "bool"),
                     ("is_staff", "bool"), ("last_login_ip", "str"),
                     ("group_id", "int"), ("plan_id", "int"),
                     ("speed_limit", "int"), ("device_limit", "int"),
                     ("online_count", "int"), ("last_login_at", "ts"),
                     ("last_online_at", "ts"),
                     ("remind_expire", "bool"),
                     ("remind_traffic", "bool"), ("expired_at", "ts"),
                     ("next_reset_at", "ts"), ("last_reset_at", "ts"),
                     ("reset_count", "int"), ("remarks", "str"),
                     ("balance_debt", "int"), ("commission_debt", "int"),
                     ("traffic_remainder_u", "int"),
                     ("traffic_remainder_d", "int"),
                     ("online_count_version", "int"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [("balance", "balance"),
                  ("commission_balance", "commission_balance")],
    },
    # --- v2 kinds (JSONL files; field list = PG columns, bundle == PG) ---
    "orders": {
        "table": "v2_order", "id_col": "id", "sequence": "v2_order_id_seq",
        "fields": _f(("id", "int"), ("invite_user_id", "int"),
                     ("user_id", "int"), ("plan_id", "int"),
                     ("coupon_id", "int"), ("payment_id", "int"),
                     ("type", "int"), ("period", "str"), ("trade_no", "str"),
                     ("callback_no", "str"), ("total_amount", "int"),
                     ("handling_amount", "int"), ("discount_amount", "int"),
                     ("surplus_amount", "int"), ("surplus_credit", "int"),
                     ("balance_amount", "int"), ("surplus_order_ids", "json"),
                     ("status", "int"), ("commission_status", "int"),
                     ("commission_balance", "int"),
                     ("actual_commission_balance", "int"),
                     ("manual_paid", "bool"), ("paid_at", "ts"),
                     ("coupon_limit_deducted", "bool"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [("total_amount", "total_amount"),
                  ("handling_amount", "handling_amount"),
                  ("discount_amount", "discount_amount"),
                  ("surplus_amount", "surplus_amount"),
                  ("surplus_credit", "surplus_credit"),
                  ("balance_amount", "balance_amount"),
                  ("commission_balance", "commission_balance"),
                  ("actual_commission_balance", "actual_commission_balance")],
    },
    "payments": {
        "table": "v2_payment", "id_col": "id", "sequence": "v2_payment_id_seq",
        "fields": _f(("id", "int"), ("uuid", "str"), ("payment", "str"),
                     ("name", "str"), ("icon", "str"), ("config", "json"),
                     ("notify_domain", "str"), ("handling_fee_fixed", "int"),
                     ("handling_fee_percent_bps", "int"), ("enable", "bool"),
                     ("sort", "int"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [("handling_fee_fixed", "handling_fee_fixed")],
    },
    "coupons": {
        "table": "v2_coupon", "id_col": "id", "sequence": "v2_coupon_id_seq",
        "fields": _f(("id", "int"), ("code", "str"), ("name", "str"),
                     ("type", "int"), ("value", "int"), ("show", "bool"),
                     ("limit_use", "int"), ("limit_use_with_user", "int"),
                     ("limit_plan_ids", "json"), ("limit_period", "json"),
                     ("started_at", "ts"), ("ended_at", "ts"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        # value is cents for type 1 (fixed) and a percent for type 2; the
        # sum is a reconciliation signal, not a money total -- see README.
        "money": [("value", "value")],
    },
    "gift_card_templates": {
        "table": "v2_gift_card_template", "id_col": "id",
        "sequence": "v2_gift_card_template_id_seq",
        "fields": _f(("id", "int"), ("name", "str"), ("description", "str"),
                     ("type", "int"), ("status", "bool"),
                     ("conditions", "json"), ("rewards", "json"),
                     ("limits", "json"), ("special_config", "json"),
                     ("icon", "str"), ("background_image", "str"),
                     ("theme_color", "str"), ("sort", "int"),
                     ("admin_id", "int"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "gift_card_codes": {
        "table": "v2_gift_card_code", "id_col": "id",
        "sequence": "v2_gift_card_code_id_seq",
        "fields": _f(("id", "int"), ("template_id", "int"), ("code", "str"),
                     ("batch_id", "str"), ("status", "int"),
                     ("user_id", "int"), ("used_at", "ts"),
                     ("expires_at", "ts"), ("actual_rewards", "json"),
                     ("usage_count", "int"), ("max_usage", "int"),
                     ("metadata", "json"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "gift_card_usages": {
        "table": "v2_gift_card_usage", "id_col": "id",
        "sequence": "v2_gift_card_usage_id_seq",
        "fields": _f(("id", "int"), ("code_id", "int"),
                     ("template_id", "int"), ("user_id", "int"),
                     ("invite_user_id", "int"), ("rewards_given", "json"),
                     ("invite_rewards", "json"), ("user_level_at_use", "int"),
                     ("plan_id_at_use", "int"), ("multiplier_bps", "int"),
                     ("ip_address", "str"), ("user_agent", "str"),
                     ("notes", "str"), ("created_at", "ts")),
        "money": [],
    },
    "commission_logs": {
        "table": "v2_commission_log", "id_col": "id",
        "sequence": "v2_commission_log_id_seq",
        "fields": _f(("id", "int"), ("invite_user_id", "int"),
                     ("user_id", "int"), ("trade_no", "str"),
                     ("order_amount", "int"), ("get_amount", "int"),
                     ("is_legacy_duplicate", "bool"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [("order_amount", "order_amount"),
                  ("get_amount", "get_amount")],
    },
    "invite_codes": {
        "table": "v2_invite_code", "id_col": "id",
        "sequence": "v2_invite_code_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"), ("code", "str"),
                     ("status", "bool"), ("pv", "int"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "tickets": {
        "table": "v2_ticket", "id_col": "id", "sequence": "v2_ticket_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"), ("subject", "str"),
                     ("level", "int"), ("status", "int"),
                     ("reply_status", "int"), ("last_reply_user_id", "int"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "ticket_messages": {
        "table": "v2_ticket_message", "id_col": "id",
        "sequence": "v2_ticket_message_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"),
                     ("ticket_id", "int"), ("message", "str"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "notices": {
        "table": "v2_notice", "id_col": "id", "sequence": "v2_notice_id_seq",
        "fields": _f(("id", "int"), ("sort", "int"), ("title", "str"),
                     ("content", "str"), ("show", "bool"), ("img_url", "str"),
                     ("tags", "json"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "knowledge": {
        "table": "v2_knowledge", "id_col": "id",
        "sequence": "v2_knowledge_id_seq",
        "fields": _f(("id", "int"), ("language", "str"), ("category", "str"),
                     ("title", "str"), ("body", "str"), ("sort", "int"),
                     ("show", "bool"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "mail_logs": {
        "table": "v2_mail_log", "id_col": "id", "sequence": "v2_mail_log_id_seq",
        "fields": _f(("id", "int"), ("email", "str"), ("subject", "str"),
                     ("template_name", "str"), ("error", "str"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "stats": {
        "table": "v2_stat", "id_col": "id", "sequence": "v2_stat_id_seq",
        "fields": _f(("id", "int"), ("record_at", "ts"),
                     ("record_type", "str"), ("order_count", "int"),
                     ("order_total", "int"), ("commission_count", "int"),
                     ("commission_total", "int"), ("paid_count", "int"),
                     ("paid_total", "int"), ("register_count", "int"),
                     ("invite_count", "int"), ("transfer_used_total", "int"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [("order_total", "order_total"),
                  ("commission_total", "commission_total"),
                  ("paid_total", "paid_total")],
    },
    "stat_users": {
        "table": "v2_stat_user", "id_col": "id",
        "sequence": "v2_stat_user_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"),
                     ("server_rate_bps", "int"), ("u", "int"), ("d", "int"),
                     ("record_type", "str"), ("record_at", "ts"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "stat_servers": {
        "table": "v2_stat_server", "id_col": "id",
        "sequence": "v2_stat_server_id_seq",
        "fields": _f(("id", "int"), ("server_id", "int"),
                     ("server_type", "str"), ("u", "int"), ("d", "int"),
                     ("record_type", "str"), ("record_at", "ts"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "server_routes": {
        "table": "v2_server_route", "id_col": "id",
        "sequence": "v2_server_route_id_seq",
        "fields": _f(("id", "int"), ("remarks", "str"), ("match", "json"),
                     ("action", "str"), ("action_value", "str"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "server_machines": {
        "table": "v2_server_machine", "id_col": "id",
        "sequence": "v2_server_machine_id_seq",
        "fields": _f(("id", "int"), ("name", "str"), ("token", "str"),
                     ("notes", "str"), ("is_active", "bool"),
                     ("last_seen_at", "ts"), ("load_status", "json"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "machine_load_history": {
        "table": "v2_server_machine_load_history", "id_col": "id",
        "sequence": "v2_server_machine_load_history_id_seq",
        "fields": _f(("id", "int"), ("machine_id", "int"),
                     ("cpu_bps", "int"), ("mem_total", "int"),
                     ("mem_used", "int"), ("disk_total", "int"),
                     ("disk_used", "int"), ("net_in_speed", "int"),
                     ("net_out_speed", "int"), ("recorded_at", "ts"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "traffic_reset_logs": {
        "table": "v2_traffic_reset_logs", "id_col": "id",
        "sequence": "v2_traffic_reset_logs_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"),
                     ("reset_type", "str"), ("reset_time", "ts"),
                     ("old_upload", "int"), ("old_download", "int"),
                     ("old_total", "int"), ("new_upload", "int"),
                     ("new_download", "int"), ("new_total", "int"),
                     ("trigger_source", "str"), ("metadata", "json"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "admin_audit_logs": {
        "table": "v2_admin_audit_log", "id_col": "id",
        "sequence": "v2_admin_audit_log_id_seq",
        "fields": _f(("id", "int"), ("admin_id", "int"), ("action", "str"),
                     ("method", "str"), ("uri", "str"),
                     ("request_data", "json"), ("ip", "str"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    "access_tokens": {
        "table": "personal_access_tokens", "id_col": "id",
        "sequence": "personal_access_tokens_id_seq",
        "fields": _f(("id", "int"), ("tokenable_type", "str"),
                     ("tokenable_id", "int"), ("name", "str"),
                     ("token", "str"), ("abilities", "json"),
                     ("last_used_at", "ts"), ("expires_at", "ts"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
    # Subscribe log/abuse (exporter-only kinds; the Rust importer side
    # is a separate follow-up — the bundle carries them, the verifier
    # hash/count-checks them, and the stand-in loads them verbatim).
    # Only bundle-emitted columns are listed: importer-defaulted
    # columns (client, success, failure_reason) are not source data.
    "subscribe_logs": {
        "table": "v2_subscribe_log", "id_col": "id",
        "sequence": "v2_subscribe_log_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"),
                     ("token_prefix", "str"), ("ip", "str"),
                     ("ip_region", "str"), ("user_agent", "str"),
                     ("created_at", "ts")),
        "money": [],
    },
    "subscribe_abuse": {
        "table": "v2_subscribe_abuse", "id_col": "id",
        "sequence": "v2_subscribe_abuse_id_seq",
        "fields": _f(("id", "int"), ("user_id", "int"),
                     ("unique_ip_count", "int"), ("ip_list", "json"),
                     ("action_taken", "str"), ("details", "json"),
                     ("created_at", "ts")),
        "money": [],
    },
    "mail_templates": {
        "table": "v2_mail_templates", "id_col": "id",
        "sequence": "v2_mail_templates_id_seq",
        "fields": _f(("id", "int"), ("name", "str"), ("subject", "str"),
                     ("content", "str"), ("created_at", "ts"),
                     ("updated_at", "ts")),
        "money": [],
    },
    "subscribe_templates": {
        "table": "v2_subscribe_templates", "id_col": "id",
        "sequence": "v2_subscribe_templates_id_seq",
        "fields": _f(("id", "int"), ("name", "str"), ("content", "str"),
                     ("created_at", "ts"), ("updated_at", "ts")),
        "money": [],
    },
}

# (child_table, child_column, parent_table) -- zero violations required.
FK_CHECKS = [
    ("v2_plan", "group_id", "v2_server_group"),
    ("v2_server", "parent_id", "v2_server"),
    ("v2_server", "machine_id", "v2_server_machine"),
    ("v2_user", "invite_user_id", "v2_user"),
    ("v2_user", "parent_id", "v2_user"),
    ("v2_user", "group_id", "v2_server_group"),
    ("v2_user", "plan_id", "v2_plan"),
    ("v2_order", "user_id", "v2_user"),
    ("v2_order", "plan_id", "v2_plan"),
    ("v2_order", "coupon_id", "v2_coupon"),
    ("v2_order", "payment_id", "v2_payment"),
    ("v2_order", "invite_user_id", "v2_user"),
    ("v2_commission_log", "invite_user_id", "v2_user"),
    ("v2_commission_log", "user_id", "v2_user"),
    ("v2_invite_code", "user_id", "v2_user"),
    ("v2_gift_card_code", "template_id", "v2_gift_card_template"),
    ("v2_gift_card_code", "user_id", "v2_user"),
    ("v2_gift_card_usage", "code_id", "v2_gift_card_code"),
    ("v2_gift_card_usage", "template_id", "v2_gift_card_template"),
    ("v2_gift_card_usage", "user_id", "v2_user"),
    ("v2_gift_card_usage", "invite_user_id", "v2_user"),
    ("v2_ticket", "user_id", "v2_user"),
    ("v2_ticket_message", "user_id", "v2_user"),
    ("v2_ticket_message", "ticket_id", "v2_ticket"),
    ("v2_stat_user", "user_id", "v2_user"),
    ("v2_stat_server", "server_id", "v2_server"),
    ("v2_traffic_reset_logs", "user_id", "v2_user"),
    ("v2_server_machine_load_history", "machine_id", "v2_server_machine"),
    ("personal_access_tokens", "tokenable_id", "v2_user"),
]

# References the exporter/importer deliberately preserve dangling
# (no PG FK; D-M43): counted and reported, never a hard failure.
FK_CHECKS_WARN = [
    ("v2_gift_card_template", "admin_id", "v2_user"),
    ("v2_admin_audit_log", "admin_id", "v2_user"),
]

# Retention cutoffs are declared per kind in the manifest; these are the
# ORIGINAL panel's own rules (app/Console/Commands/ResetLog.php, run daily
# as `reset:log`, and the machine heartbeat controller):
# stat_user/stat_server older than 2 calendar months are deleted,
# admin_audit_log older than 3 calendar months is deleted, machine load
# history older than 24h is deleted. Mail logs and the aggregate `v2_stat`
# are NOT pruned by the original -- retention is "full" for those two.
RETENTION_TS_COLUMN = {
    "stat_users": "record_at",
    "stat_servers": "record_at",
    "admin_audit_logs": "created_at",
    "machine_load_history": "recorded_at",
}

# Dropped kinds that still have a target table: the verifier counts the
# table even though the kind has no import spec.
DROPPED_TABLES = {
    "plugins": "v2_plugins",
}

# The 8 builtin plugin rows Phase 0 seeds on every fresh target DB
# (migrations/20261206000002_plugin_phase0.sql: `ON CONFLICT DO NOTHING`,
# `source='builtin'`, `is_protected=TRUE`). User decision: NO plugin
# data is migrated at all, so a target row whose `code` is not one of
# these is a legacy row that must not be there; the 8 builtins are
# expected present. `check_dropped` enforces both halves (R-M5).
BUILTIN_PLUGIN_CODES = (
    "telegram", "alipay_f2f", "epay", "stripe", "btcpay", "coinbase",
    "coinpayments", "mgate",
)

# ---------------------------------------------------------------------------
# v1 bundle transforms (mirror docs/migration-bundle.md v1 exactly).
# The bundle stores pre-transform values; the target stores post-transform
# values. Both sides are canonicalized AFTER applying these, so the hash
# proves the importer applied the same transform the spec describes.
# ---------------------------------------------------------------------------

GB = 1 << 30


def _parse_i64_str_round21(text):
    """Round-21 D21-P2-1 (`round21_verify_dirty_shapes`):
    i64::from_str mirror that never feeds a >4300-digit string
    to Python int() (which raises an uncaught ValueError --
    the crash form). Returns None on any parse failure,
    including out-of-i64 range; callers apply their importer's
    failure disposition (drop / invalid / BundleError)."""
    # Rust-whitespace only: Python strip() also eats \x1c-\x1f,
    # which Rust trim does not (round-16 mirror).
    t = text.strip(" \t\n\r\x0b\x0c") if isinstance(text, str) else text
    if not isinstance(t, str) or not re.fullmatch(r"[+-]?[0-9]+", t):
        return None
    digits = t.lstrip("+-").lstrip("0") or "0"
    if len(digits) > 19:
        return None
    value = int(t.lstrip("+-").lstrip("0") or "0")
    if t.startswith("-"):
        value = -value
    if not (-(2 ** 63) <= value < 2 ** 63):
        return None
    return value


def plan_transfer_to_bytes(value):
    """Same heuristic as the importer's plan_transfer_to_bytes: a value
    below 1,048,576 is a GB count, anything larger is already bytes."""
    if value is None:
        return None
    # Round-19 D19-P2-1: int(inf) raises OverflowError, not
    # ValueError; a non-finite dirty-bundle value must not
    # crash verify with no conclusion.
    if isinstance(value, float) and not math.isfinite(value):
        return None
    try:
        n = int(value)
    except (TypeError, ValueError, OverflowError):
        return value
    return n * GB if n < 1_048_576 else n


def parse_rate_to_bps(rate, rate_bps):
    """Mirror importer parse_rate_to_bps + clamp(0, 1_000_000)
    (D15-P2-3 `round15_verify_mirror`): explicit rate_bps wins
    (clamped), else decimal string with 5th-digit rounding,
    Rust trim (\x1c forms are garbage -> 0), garbage -> 0."""
    if rate_bps is not None:
        # Round-20 D20-P2-1: rate_bps is Option<i64> in the
        # importer (serde rejects str/list/float); mirror
        # without crashing -- dirty type keeps verbatim
        # (hash-red), bool is not an i64 either.
        if isinstance(rate_bps, bool) \
                or not isinstance(rate_bps, int):
            return rate_bps
        return max(0, min(1_000_000, rate_bps))
    if rate is None:
        return 10000
    s = _rust_trim(str(rate))
    if not s:
        return 10000
    sign = 1
    if s.startswith("-"):
        sign, s = -1, s[1:]
    elif s.startswith("+"):
        s = s[1:]
    whole, _, frac = s.partition(".")
    if (not whole and not frac) or not whole.isascii() \
            or not frac.isascii() \
            or (whole and not whole.isdigit()) \
            or (frac and not frac.isdigit()):
        return 0
    # Round-21 (`round21_verify_dirty_shapes`): a 5000-digit
    # whole part crashed int(); anything past 7 significant
    # digits clamps the same way the importer clamp does.
    whole_digits = whole.lstrip("0")
    if len(whole_digits) > 7:
        return 1_000_000 if sign > 0 else 0
    whole_n = int(whole_digits) if whole_digits else 0
    frac_n = int((frac + "0000")[:4]) if frac else 0
    if len(frac) > 4 and frac[4] >= "5":
        frac_n += 1
    value = sign * (whole_n * 10000 + frac_n)
    return max(0, min(1_000_000, value))


def _ryu_format_float(value):
    """Mirror Rust ryu pretty format (serde_json Number::to_string),
    round-11 D observation: -0.0 keeps its sign, 1e16/1e-7 have no
    '+' or leading-zero exponent, 0.00001 stays decimal, and a
    single-digit mantissa has no '.0' (1e30). Python repr supplies
    the same shortest round-trip digits; only layout differs."""
    if value == 0.0:
        return "-0.0" if repr(value).startswith("-") else "0.0"
    sign = "-" if value < 0 else ""
    text = repr(abs(value)).lower()
    mantissa, _, exp = text.partition("e")
    exp10 = int(exp) if exp else 0
    int_part, _, frac_part = mantissa.partition(".")
    digits = (int_part + frac_part).lstrip("0")
    k = exp10 - len(frac_part)
    trimmed = digits.rstrip("0")
    k += len(digits) - len(trimmed)
    digits = trimmed
    length = len(digits)
    kk = length + k  # 10^(kk-1) <= value < 10^kk
    if 0 <= k and kk <= 16:
        body = digits + "0" * k + ".0"
    elif 0 < kk <= 16:
        body = digits[:kk] + "." + digits[kk:]
    elif -5 < kk <= 0:
        body = "0." + "0" * (-kk) + digits
    elif length == 1:
        body = f"{digits}e{kk - 1}"
    else:
        body = f"{digits[0]}.{digits[1:]}e{kk - 1}"
    return sign + body

def encode_setting_value(value):
    """Mirror of SettingService::encode_setting_value: string verbatim,
    bool -> "1"/"0", number -> decimal, array/object -> compact JSON,
    null -> NULL."""
    if value is None:
        return None
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, str):
        return value
    if isinstance(value, (int, float)):
        # Round-10 D10-P2-6: Rust serde_json Number::to_string
        # keeps the float shape (1.0 -> "1.0"), not "1".
        # Round-20 D20-P2-1: integers outside [i64, u64] are
        # f64 in serde (99999999999999999999 -> "1e20"), not
        # the verbatim decimal -- _rust_number_str owns that.
        return _rust_number_str(value)
    # Round-20 D20-P2-1: array/object settings encode as
    # serde compact JSON: numbers normalized to serde widths
    # and floats in ryu form ([1e16, 999...] ->
    # "[1e16,1e20]"), not Python json.dumps ("[1e+16,999...]").
    # NOT _serde_number_normalize_round19: that is the jsonb
    # form (1e16 -> exact integer); settings encode is the
    # serde Value form, where 1e16 stays "1e16" and only
    # over-range integers become f64.
    def _settings_numbers(v):
        if isinstance(v, bool) or v is None or isinstance(v, str):
            return v
        if isinstance(v, int):
            if _I64_MIN_ROUND18 <= v <= 2 ** 64 - 1:
                return v
            try:
                f = float(v)
            except OverflowError:
                return v
            return f if math.isfinite(f) else v
        if isinstance(v, list):
            return [_settings_numbers(x) for x in v]
        if isinstance(v, dict):
            return {k: _settings_numbers(x) for k, x in v.items()}
        return v
    return _serde_compact_json_round20(_settings_numbers(value))


def ip_int_to_dotted(value):
    if value is None:
        return None
    if isinstance(value, str):
        return value
    if isinstance(value, float) and not math.isfinite(value):
        return None
    try:
        n = int(value)
    except (TypeError, ValueError, OverflowError):
        return str(value)
    return ".".join(str((n >> s) & 0xFF) for s in (24, 16, 8, 0))


def ts_or_none(value):
    """Unix seconds -> epoch int; 0 / negative / missing -> NULL (the
    importer maps those to NULL, except created_at/updated_at fallbacks,
    which the bundle already resolves)."""
    if value is None:
        return None
    try:
        n = int(value)
    except (TypeError, ValueError, OverflowError):
        return None
    # Round-27 D27-P2-7 (`round27_verify_importer_parity9`):
    # chrono timestamp_opt upper bound (9999-12-31T23:59:59Z);
    # importer ts_opt/ts_or_now replace larger values with
    # NULL/NOW, so loaded form is None (target blanking then
    # covers NOW columns).
    return n if 0 < n <= 253402300799 else None


def _json_or_none(value):
    """JSON column value: a JSON value passes through; a JSON-encoded
    string is parsed; an unparseable string is kept verbatim (the
    importer does the same for nullable JSONB cells)."""
    if value is None:
        return None
    if isinstance(value, str):
        try:
            # Round-19 D19-P2-1: serde loads -- "[NaN]" /
            # "1e999" fail like the importer and the string
            # is kept verbatim, not parsed to nan/inf.
            return _serde_number_normalize_round19(
                _loads_serde_round18(value))
        except (ValueError, TypeError):
            return value
    try:
        return _serde_number_normalize_round19(value)
    except ValueError:
        return None


def _int_or_none(value):
    if value is None:
        return None
    # Round-19 D19-P2-1: int(inf) OverflowError crashed
    # verify; _int_or_none(nan) kept nan verbatim into the
    # hash. Non-finite mirrors serde rejection as None.
    if isinstance(value, float) and not math.isfinite(value):
        return None
    try:
        return int(value)
    except (TypeError, ValueError, OverflowError):
        return value



# Round-7 D7-P2-4: verify-side mirrors of importer transforms so
# hash comparison does not report false diffs (mux/shape strip,
# commission/discount clamp, telegram 0->NULL, protected settings).
# NOTE: hand-copied from the importer's protected-key list in
# crates/core/src/ops_cli.rs -- keep the two in sync.
PROTECTED_SETTING_KEYS = {
    "legacy_password_verify_enabled", "node_auth_require_machine_token",
    "telegram_api_base_allow_private", "admin_two_factor_enabled",
    "admin_captcha_enable_explicit",
}


def _is_protected_setting(name):
    # Round-8 D8-P2-1: importer trims+lowercases before matching.
    normalized = _ascii_lower(_rust_trim(str(name)))  # D15-P2-3
    return normalized in PROTECTED_SETTING_KEYS or normalized.startswith("update.")


def _clamp_or_none(v, lo, hi):
    # Round-20 D20-P2-1: dirty non-numeric types (str/list)
    # crashed max/min; keep them verbatim so the hash reds
    # instead of verify dying with no conclusion. The
    # importer serde-rejects such bundles outright.
    if v is None or isinstance(v, bool) \
            or not isinstance(v, (int, float)):
        return v
    if isinstance(v, float) and not math.isfinite(v):
        return v
    return max(lo, min(hi, v))


def _sanitize_mux(server_type, settings):
    if not isinstance(settings, dict):
        return settings
    # Round-14 D14-P2-3: Rust trim+ascii-lower, not Python
    # strip/lower (\x1c-wrapped forms must mirror the importer).
    ty = _ascii_lower(_rust_trim(str(server_type or "")))
    flow = settings.get("flow")
    vision = isinstance(flow, str) and _ascii_lower(
        _rust_trim(flow)).startswith("xtls-rprx-vision")
    # Round-14 D14-P2-2: v2ray is vmess; mux survives.
    supports = ty in ("vmess", "v2ray", "vless", "trojan", "anytls")
    mux = settings.get("multiplex")
    if isinstance(mux, bool):
        if mux and (vision or not supports):
            settings["multiplex"] = False
        return settings
    if not isinstance(mux, dict):
        if mux is not None:
            settings.pop("multiplex", None)
        return settings
    mux.pop("brutal", None)
    if ty == "anytls":
        for field in ("protocol", "padding", "max_connections", "min_streams"):
            mux.pop(field, None)
    proto = mux.get("protocol")
    if proto is not None:
        norm = (_ascii_lower(_rust_trim(proto))
                if isinstance(proto, str) else None)
        if norm in ("smux", "yamux", "h2mux"):
            mux["protocol"] = norm
        else:
            mux.pop("protocol", None)
    for field, cap in (("max_connections", 1024), ("min_streams", 65535),
                       ("max_streams", 1024 if ty == "anytls" else 65535)):
        v = mux.get(field)
        if isinstance(v, bool) or not isinstance(v, int):
            if v is not None:
                mux.pop(field, None)
        else:
            mux[field] = max(0, min(cap, v))
    for field in ("enabled", "padding"):
        v = mux.get(field)
        if v is not None and not isinstance(v, bool):
            mux.pop(field, None)
    def count(name):
        v = mux.get(name)
        return v if isinstance(v, int) and not isinstance(v, bool) else 0
    if count("max_connections") > 0 and (count("min_streams") > 0
                                         or count("max_streams") > 0):
        mux.pop("min_streams", None)
        mux.pop("max_streams", None)
    if count("max_streams") > 0 and count("min_streams") > count("max_streams"):
        mux["min_streams"] = count("max_streams")
    if mux.get("enabled") is True and ((vision and ty == "vless")
                                       or not supports):
        mux["enabled"] = False
        mux["padding"] = False
    if mux.get("enabled") is not True and mux.get("padding") is True:
        mux["padding"] = False
    for k in list(mux):
        if k not in ("enabled", "protocol", "max_connections",
                     "min_streams", "max_streams", "padding"):
            mux.pop(k, None)
    return settings


# Round-13 D13-P2-2: mirror Rust str::trim (Unicode White_Space
# set) and to_ascii_lowercase exactly. Python str.strip() also
# strips \x1c-\x1f and str.lower() folds e.g. Kelvin sign to k,
# both of which the Rust importer/save faces reject/keep, so the
# mirror used to false-green those shapes.
_RUST_WS = ("\t\n\x0b\x0c\r \x85\xa0\u1680"
            "\u2000\u2001\u2002\u2003\u2004\u2005\u2006"
            "\u2007\u2008\u2009\u200a\u2028\u2029\u202f"
            "\u205f\u3000")


def _rust_trim(s):
    return s.strip(_RUST_WS)


def _ascii_lower(s):
    return "".join(chr(ord(c) + 32) if "A" <= c <= "Z" else c
                   for c in s)


def _ascii_upper(s):
    # Round-16 D16-P2-2 (`round16_verify_mirror`): mirror Rust
    # to_ascii_uppercase (Python upper() folds non-ASCII).
    return "".join(chr(ord(c) - 32) if "a" <= c <= "z" else c
                   for c in s)


def _tls_boolish(v):
    if isinstance(v, bool):
        return v
    if isinstance(v, str):
        return {"true": True, "1": True,
                "false": False, "0": False}.get(_rust_trim(v))
    if isinstance(v, int) and v in (0, 1):
        return bool(v)
    return None


def _mirror_tls_object(tls):
    """Mirror of sanitize_tls_object (ops_cli.rs, D11-P1-1)."""
    sn = tls.get("server_name")
    if sn is not None:
        if isinstance(sn, str) and len(_rust_trim(sn).encode()) <= 1024:
            tls["server_name"] = _rust_trim(sn)
        else:
            tls.pop("server_name", None)
    ai = tls.get("allow_insecure")
    if ai is not None:
        b = _tls_boolish(ai)
        if b is None:
            tls.pop("allow_insecure", None)
        else:
            tls["allow_insecure"] = b
    alpn = tls.get("alpn")
    if alpn is not None:
        if isinstance(alpn, list):
            tls["alpn"] = [_rust_trim(x) for x in alpn
                           if isinstance(x, str) and _rust_trim(x)
                           and len(_rust_trim(x).encode()) <= 64][:16]
        elif isinstance(alpn, str):
            tls["alpn"] = [_rust_trim(x) for x in alpn.split(",")
                           if _rust_trim(x) and len(_rust_trim(x).encode()) <= 64][:16]
        else:
            tls.pop("alpn", None)
    ech = tls.get("ech")
    if ech is not None:
        if isinstance(ech, dict):
            en = ech.get("enabled")
            if en is not None:
                b = _tls_boolish(en)
                if b is None:
                    ech.pop("enabled", None)
                else:
                    ech["enabled"] = b
            for key in ("config", "key"):
                v = ech.get(key)
                if v is not None and not (
                        isinstance(v, str) and len(v.encode()) <= 16384):
                    ech.pop(key, None)
        else:
            tls.pop("ech", None)
    return tls


def _sanitize_shapes(out):
    settings = out.get("protocol_settings")
    if settings is not None and not isinstance(settings, dict):
        settings = {}
        out["protocol_settings"] = settings
    if isinstance(settings, dict):
        for field in ("tls_settings", "network_settings"):
            v = settings.get(field)
            if v is not None and not isinstance(v, dict):
                settings.pop(field, None)
        flow = settings.get("flow")
        if flow is not None and not isinstance(flow, str):
            settings.pop("flow", None)
        fm = settings.get("finalmask")
        if fm is not None and not isinstance(fm, dict):
            settings.pop("finalmask", None)
        ns = settings.get("network_settings")
        if isinstance(ns, dict):
            extra = ns.get("extra")
            host_header = (
                _ascii_lower(_rust_trim(str(settings.get("network") or ""))) == "xhttp"  # D15-P2-2
                and isinstance(extra, dict)
                and isinstance(extra.get("headers"), dict)
                and any(_ascii_lower(_rust_trim(k)) == "host"
                        for k in extra["headers"]))
            if (extra is not None and not isinstance(extra, dict)) or host_header:
                ns.pop("extra", None)
        # Round-9 D9-P2-3 mirror: tls/network/cipher.
        # Round-11 D11-P1-1: hysteria/tuic/anytls tls is an
        # object; mirror sanitize_tls_object (ops_cli.rs).
        tls = settings.get("tls")
        if tls is not None:
            ty = _ascii_lower(_rust_trim(str(out.get("type") or "")))
            if ty in ("hysteria", "hysteria2", "tuic", "anytls"):  # D13-P2-1 alias
                if isinstance(tls, dict):
                    _mirror_tls_object(tls)
                    if len(json.dumps(tls, separators=(",", ":"),
                              ensure_ascii=False).encode()) > 32768:
                        settings.pop("tls", None)
                else:
                    settings.pop("tls", None)
            else:
                norm = None
                if isinstance(tls, bool):
                    norm = 1 if tls else 0
                elif isinstance(tls, str):
                    norm = {"true": 1, "false": 0, "0": 0, "1": 1,
                            "2": 2}.get(_rust_trim(tls))
                elif isinstance(tls, int) and tls in (0, 1, 2):
                    norm = tls
                if norm is None:
                    settings.pop("tls", None)
                else:
                    settings["tls"] = norm
        network = settings.get("network")
        if network is not None:
            norm = _ascii_lower(_rust_trim(network)) if isinstance(network, str) else None
            if norm in ("tcp", "ws", "grpc", "http", "h2", "xhttp",
                        "httpupgrade", "kcp", "quic"):
                settings["network"] = norm
            else:
                settings.pop("network", None)
        cipher = settings.get("cipher")
        if cipher is not None:
            import re as _re
            norm = _ascii_lower(_rust_trim(cipher)) if isinstance(cipher, str) else None
            if norm and len(norm) <= 64 and _re.fullmatch(r"[a-z0-9._-]+", norm):
                settings["cipher"] = norm
            else:
                settings.pop("cipher", None)
        lip = settings.get("listen_ip")
        if lip is not None:
            # Round-14 D14-P2-3: Rust trim + IpAddr parse --
            # \x1c-wrapped and IPv6 scope (%zone) forms are
            # stripped by the importer, so mirror that.
            ok = isinstance(lip, str) and (
                not _rust_trim(lip)
                or ("%" not in _rust_trim(lip)
                    and _is_ip(_rust_trim(lip))))
            if not ok:
                settings.pop("listen_ip", None)
    for field in ("custom_outbounds", "custom_routes"):
        v = out.get(field)
        if v is not None and not isinstance(v, list):
            out[field] = None
    return out


def _is_ip(text):
    import ipaddress
    try:
        ipaddress.ip_address(text)
        return True
    except ValueError:
        return False


_CANONICAL_PAYMENT = {
    "alipayf2f": "AlipayF2F", "alipay_f2f": "AlipayF2F",
    "epay": "EPay",
    "stripe": "Stripe", "stripecheckout": "Stripe",
    "stripecredit": "Stripe", "stripealipay": "Stripe",
    "stripewepay": "Stripe", "stripeall": "Stripe",
    "btcpay": "BTCPay", "coinbase": "Coinbase",
    "coinpayments": "CoinPayments", "mgate": "MGate",
}


def _round_half_up(x):
    from decimal import Decimal, ROUND_HALF_UP
    # Round-20 D20-P2-1: percent=1e308 -> Decimal quantize
    # InvalidOperation crash; the importer saturates via
    # clamp. Clamp far above any bps magnitude first.
    if isinstance(x, float) and not math.isfinite(x):
        x = 10 ** 18 if x > 0 else -(10 ** 18)
    x = max(-(10 ** 18), min(10 ** 18, x))
    return int(Decimal(str(x)).quantize(Decimal("1"), rounding=ROUND_HALF_UP))


_STRIPE_UNSUPPORTED_CURRENCIES = {
    "BIF", "CLP", "DJF", "GNF", "JPY", "KMF", "KRW", "MGA", "PYG",
    "RWF", "UGX", "VND", "VUV", "XAF", "XOF", "XPF",
    "BHD", "IQD", "JOD", "KWD", "LYD", "OMR", "TND",
}

_PAYMENT_REQUIRED = {
    "AlipayF2F": ("app_id", "private_key", "public_key"),
    "EPay": ("url", "pid", "key"),
    "Stripe": ("stripe_sk_live", "stripe_webhook_key"),
    "BTCPay": ("btcpay_url", "btcpay_storeId", "btcpay_api_key",
               "btcpay_webhook_key"),
    "Coinbase": ("coinbase_url", "coinbase_api_key",
                 "coinbase_webhook_key"),
    "CoinPayments": ("coinpayments_merchant_id",
                     "coinpayments_ipn_secret", "coinpayments_currency"),
    "MGate": ("mgate_url", "mgate_app_id", "mgate_app_secret"),
}


def _payment_config_invalid(canonical, config):
    """Mirror of validate_payment_config (admin/mod.rs): required
    keys, https URL shape, currency shape, Stripe decimals,
    payment_method_types, webhook tolerance."""
    if not isinstance(config, dict):
        return True
    for key in _PAYMENT_REQUIRED.get(canonical, ()):
        v = config.get(key)
        ok = (isinstance(v, str) and bool(_rust_trim(v))) or (
            key == "pid" and isinstance(v, (int, float))
            and not isinstance(v, bool))
        if not ok:
            return True
    for key in ("url", "btcpay_url", "coinbase_url", "mgate_url",
                "gateway_url", "stripe_api_base"):
        v = config.get(key)
        if v is None:
            continue
        if not isinstance(v, str):
            return True
        s = _rust_trim(v)
        if not s:
            continue
        if (not _ascii_lower(s).startswith("https://") or "?" in s
                or "#" in s or any(c in _RUST_WS for c in s)
                or not s[8:].split("/")[0]):
            return True
    for key in ("currency", "mgate_source_currency",
                "coinpayments_currency", "coinbase_currency",
                "btcpay_currency"):
        v = config.get(key)
        if v is None:
            continue
        if not isinstance(v, str):
            return True
        s = _rust_trim(v)
        if s and not (3 <= len(s) <= 8 and s.isascii()
                      and s.isalnum()):
            return True
    if canonical == "Stripe":
        cur = config.get("currency")
        if isinstance(cur, str) and _rust_trim(cur) and \
                _ascii_upper(_rust_trim(cur)) in _STRIPE_UNSUPPORTED_CURRENCIES:
            return True
    v = config.get("payment_method_types")
    if v is not None:
        if not isinstance(v, str) or not all(
                not _rust_trim(m) or all(c.isascii() and (c.isalnum() or c == "_")
                                     for c in _rust_trim(m))
                for m in v.split(",")):
            return True
    v = config.get("webhook_tolerance_secs")
    if v is not None and not (isinstance(v, str) and not _rust_trim(v)):
        n = None
        if isinstance(v, int) and not isinstance(v, bool):
            n = v
        elif isinstance(v, str):
            t = _rust_trim(v)
            # Round-21 (`round21_verify_dirty_shapes`):
            # over-long digit string = parse failure = invalid.
            n = _parse_i64_str_round21(t)
        if n is None or not (0 <= n <= 3600):
            return True
    return False


def _mirror_payment_row(out, row):
    # Round-9 D9-P2-2 + round-10 D10-P2-1: mirror importer payment
    # scrub fully -- canonical driver (unknown: trim + truncate 32,
    # force-disable), enable missing -> False, currency-draft /
    # required-config force-disable, half-up percent->bps like
    # Rust f64::round, fixed clamp 0..=10_000_000.
    if out.get("handling_fee_percent_bps") is None:
        pct = row.get("handling_fee_percent")
        if isinstance(pct, (int, float)) and not isinstance(pct, bool):
            out["handling_fee_percent_bps"] = _round_half_up(pct * 100)
    out["handling_fee_percent_bps"] = _clamp_or_none(
        out.get("handling_fee_percent_bps"), 0, 10000)
    if out.get("handling_fee_fixed") is not None:
        # Round-20 D20-P2-1: Option<i64> in the importer;
        # str/list/dict crashed max/min. Dirty types keep
        # verbatim (hash-red, no crash).
        _fixed = out["handling_fee_fixed"]
        if isinstance(_fixed, int) and not isinstance(_fixed, bool):
            out["handling_fee_fixed"] = max(0, min(10_000_000, _fixed))
    if out.get("enable") is None:
        out["enable"] = False
    method = out.get("payment")
    canonical = None
    if isinstance(method, str):
        canonical = _CANONICAL_PAYMENT.get(_ascii_lower(_rust_trim(method)))  # D15-P2-3
        if canonical is None:
            out["payment"] = _rust_trim(method)[:32]
            if out.get("enable"):
                out["enable"] = False
        else:
            out["payment"] = canonical
    if canonical is not None:
        config = _json_or_none(out.get("config"))
        if not isinstance(config, dict):
            config = {}
        currency_bad = (
            canonical == "Stripe"
            and isinstance(config.get("currency"), str)
            and bool(_rust_trim(config["currency"]))
            and _ascii_upper(_rust_trim(config["currency"]))
            in _STRIPE_UNSUPPORTED_CURRENCIES)
        if currency_bad or (out.get("enable")
                            and _payment_config_invalid(canonical, config)):
            out["enable"] = False
    return out


_GIFT_INTEGER_KEYS = {
    "balance", "expire_days", "plan_validity_days", "plan_id",
    "device_limit", "registered_after", "registered_before",
    "min_account_age_days", "max_account_age_days", "min_balance",
    "max_balance", "min_invitees", "new_user_max_days",
    "max_use_per_user", "cooldown_hours", "max_total_uses",
    "start_time", "end_time", "weight",
}
_GIFT_ID_LIST_KEYS = {"group_ids", "plan_ids", "allowed_plans"}


def _mirror_gift_integer(value, key):
    """Mirror of normalize_integer_float (gift_card.rs).

    Round-11 D observation: Python int() is wider than Rust
    i64::from_str (underscores, Unicode digits, unbounded
    range) -- restrict to ASCII digits and i64 range so verify
    does not bless a bundle the importer aborts on."""
    if isinstance(value, str):
        text = _rust_trim(value)  # round16_verify_mirror
        # Round-21 (`round21_verify_dirty_shapes`): over-long
        # digit string takes the BundleError path, not a bare
        # ValueError crash. (Error text truncates the value so
        # a 5000-digit string is not echoed whole.)
        n = _parse_i64_str_round21(text)
        if n is None:
            raise BundleError(
                f"gift template {key} must be an integer, "
                f"got {value!r:.80}")
        return n
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise BundleError(
            f"gift template {key} must be an integer, got {value!r}")
    if isinstance(value, float):
        if value.is_integer() and -(2 ** 63) <= value < 2 ** 63:
            return int(value)
        raise BundleError(
            f"gift template {key} must be an integer, got {value!r}")
    if not (-(2 ** 63) <= value < 2 ** 63):
        raise BundleError(
            f"gift template {key} must be an integer, got {value!r}")
    return value


def _mirror_gift_integers(value):
    """Round-10 D10-P2-6: mirror importer gift-template integer
    normalization so "100"/100.0/100 hash identically."""
    if isinstance(value, dict):
        out = {}
        for k, v in value.items():
            if k in _GIFT_INTEGER_KEYS:
                out[k] = _mirror_gift_integer(v, k)
            elif k in _GIFT_ID_LIST_KEYS and isinstance(v, list):
                out[k] = [_mirror_gift_integer(item, k) for item in v]
            else:
                out[k] = _mirror_gift_integers(v)
        return out
    if isinstance(value, list):
        return [_mirror_gift_integers(v) for v in value]
    return value


_GIFT_CONDITION_KEYS = {
    "group_ids", "plan_ids", "allowed_plans", "require_active_plan",
    "require_no_active_plan", "registered_after", "registered_before",
    "min_account_age_days", "max_account_age_days", "min_balance",
    "max_balance", "min_used_traffic_gb", "max_used_traffic_gb",
    "min_traffic_used_ratio", "min_invitees", "new_user_only",
    "new_user_max_days", "paid_user_only", "require_invite",
}
_GIFT_LIMIT_KEYS = {"max_use_per_user", "cooldown_hours", "max_total_uses"}
_GIFT_SPECIAL_KEYS = {"start_time", "end_time", "festival_bonus",
                      "random_rewards"}
_GIFT_REWARD_KEYS = {
    "balance", "transfer_enable", "expire_days", "plan_validity_days",
    "plan_id", "reset_package", "reset_traffic", "device_limit",
    "invite_reward_rate",
}


def _gift_is_int(v):
    return isinstance(v, int) and not isinstance(v, bool)


# Round-17 D17-P2-1 (`round17_gift_cond_num`): Rust f64
# FromStr grammar -- ASCII digits only, no underscores, no
# Python-only whitespace (\x1c etc. is not Rust whitespace).
# inf/infinity/NaN are accepted by both parsers and the
# downstream range checks treat them the same way.
_RUST_F64_RE = re.compile(
    r"^[+-]?((?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)"
    r"(?:[eE][+-]?[0-9]+)?|inf(?:inity)?|nan)$",
    re.IGNORECASE)


def _gift_cond_num(obj, key):
    v = obj.get(key)
    if isinstance(v, bool):
        return None
    if isinstance(v, (int, float)):
        # Round-20 D20-P2-1: float(10**400) OverflowError.
        try:
            return float(v)
        except OverflowError:
            return None
    if isinstance(v, str):
        text = _rust_trim(v)
        if not _RUST_F64_RE.match(text):
            return None
        try:
            return float(text)
        except ValueError:
            return None
    return None


def _gift_reward_entry_invalid(obj, allow_weight=False):
    """Mirror of validate_reward_entry_inner (gift_card.rs)."""
    if not isinstance(obj, dict):
        return True
    for k in obj:
        if allow_weight and k == "weight":
            continue
        if k not in _GIFT_REWARD_KEYS:
            return True
    for k in ("balance", "expire_days", "plan_validity_days",
              "plan_id", "device_limit"):
        if k in obj and not _gift_is_int(obj[k]):
            return True
    for k in ("reset_package", "reset_traffic"):
        if k in obj and not isinstance(obj[k], bool):
            return True
    if _gift_is_int(obj.get("balance")) and obj["balance"] < 0:
        return True
    if "transfer_enable" in obj:
        v = obj["transfer_enable"]
        if isinstance(v, bool) or not isinstance(v, (int, float)) \
                or v != v or v in (float("inf"), float("-inf")) or v <= 0:
            return True
    if "invite_reward_rate" in obj:
        r = _gift_cond_num(obj, "invite_reward_rate")
        if r is None or not (0.0 <= r <= 1.0):
            return True
    for k in ("expire_days", "plan_validity_days"):
        if _gift_is_int(obj.get(k)) and not (1 <= obj[k] <= 36500):
            return True
    if _gift_is_int(obj.get("plan_id")):
        if obj["plan_id"] <= 0:
            return True
        validity = obj.get("plan_validity_days")
        if not (_gift_is_int(validity) and validity > 0):
            validity = obj.get("expire_days")
        if not (_gift_is_int(validity) and validity > 0):
            return True
    if _gift_is_int(obj.get("device_limit")) and not (
            1 <= obj["device_limit"] <= 2 ** 31 - 1):
        return True
    return False


def _gift_template_invalid(out):
    """Mirror of the four importer validators (conditions /
    limits / special / rewards by card type). Round-11 D11-P2-1:
    an invalid template imports DISABLED; verify must expect
    status=False or it reports a false diff."""
    conds = out.get("conditions")
    if conds is not None:
        if not isinstance(conds, dict):
            return True
        if any(k not in _GIFT_CONDITION_KEYS for k in conds):
            return True
        for k in ("registered_after", "registered_before",
                  "min_account_age_days", "max_account_age_days",
                  "min_balance", "max_balance", "min_invitees",
                  "new_user_max_days"):
            if k in conds and not _gift_is_int(conds[k]):
                return True
        for k in _GIFT_ID_LIST_KEYS:
            if k in conds:
                v = conds[k]
                if not isinstance(v, list) or not (1 <= len(v) <= 100) \
                        or any(not _gift_is_int(x) or x <= 0 for x in v):
                    return True
        for k in ("min_used_traffic_gb", "max_used_traffic_gb",
                  "min_traffic_used_ratio"):
            if k in conds:
                v = conds[k]
                if isinstance(v, bool) or not isinstance(v, (int, float)) \
                        or v != v or v in (float("inf"), float("-inf")):
                    return True
        for k in ("require_active_plan", "require_no_active_plan",
                  "new_user_only", "paid_user_only", "require_invite"):
            if k in conds and not isinstance(conds[k], bool):
                return True
        if conds.get("require_active_plan") and \
                conds.get("require_no_active_plan"):
            return True
        after, before = conds.get("registered_after"), \
            conds.get("registered_before")
        if _gift_is_int(after) and _gift_is_int(before) and after >= before:
            return True
        for lo_k, hi_k in (("min_account_age_days", "max_account_age_days"),
                           ("min_balance", "max_balance")):
            lo, hi = conds.get(lo_k), conds.get(hi_k)
            if _gift_is_int(lo) and lo < 0:
                return True
            if _gift_is_int(hi) and hi < 0:
                return True
            if _gift_is_int(lo) and _gift_is_int(hi) and lo > hi:
                return True
        for lo_k, hi_k in (("min_used_traffic_gb", "max_used_traffic_gb"),):
            lo = _gift_cond_num(conds, lo_k)
            hi = _gift_cond_num(conds, hi_k)
            if lo is not None and lo < 0:
                return True
            if hi is not None and hi < 0:
                return True
            if lo is not None and hi is not None and lo > hi:
                return True
        ratio = _gift_cond_num(conds, "min_traffic_used_ratio")
        if ratio is not None and not (0.0 <= ratio <= 1.0):
            return True
        if _gift_is_int(conds.get("min_invitees")) \
                and conds["min_invitees"] < 1:
            return True
        if _gift_is_int(conds.get("new_user_max_days")) and not (
                1 <= conds["new_user_max_days"] <= 36500):
            return True
    limits = out.get("limits")
    if limits is not None:
        if not isinstance(limits, dict):
            return True
        if any(k not in _GIFT_LIMIT_KEYS for k in limits):
            return True
        for k in _GIFT_LIMIT_KEYS:
            if k in limits and not _gift_is_int(limits[k]):
                return True
        if _gift_is_int(limits.get("max_use_per_user")) \
                and limits["max_use_per_user"] < 1:
            return True
        if _gift_is_int(limits.get("cooldown_hours")) and not (
                0 <= limits["cooldown_hours"] <= 36500 * 24):
            return True
        if _gift_is_int(limits.get("max_total_uses")) \
                and limits["max_total_uses"] < 1:
            return True
    special = out.get("special_config")
    has_pool = False
    if special is not None:
        if not isinstance(special, dict):
            return True
        if any(k not in _GIFT_SPECIAL_KEYS for k in special):
            return True
        for k in ("start_time", "end_time"):
            if k in special and not _gift_is_int(special[k]):
                return True
        start, end = special.get("start_time"), special.get("end_time")
        if _gift_is_int(start) and _gift_is_int(end) and start >= end:
            return True
        if "festival_bonus" in special:
            bonus = _gift_cond_num(special, "festival_bonus")
            if bonus is None or not (1.0 <= bonus <= 10.0):
                return True
        if "random_rewards" in special:
            pool = special["random_rewards"]
            if not isinstance(pool, list) or not pool or len(pool) > 100:
                return True
            has_pool = True
            for item in pool:
                if not isinstance(item, dict):
                    return True
                if not _gift_is_int(item.get("weight")) \
                        or not (1 <= item["weight"] <= 1_000_000):
                    return True
                if _gift_reward_entry_invalid(item, allow_weight=True):
                    return True
    rewards = out.get("rewards")
    if not isinstance(rewards, dict):
        return True
    if _gift_reward_entry_invalid(rewards):
        return True
    card_type = out.get("type")
    if card_type == 1:
        return not (_gift_is_int(rewards.get("balance"))
                    and rewards["balance"] > 0)
    if card_type == 2:
        return not (_gift_is_int(rewards.get("plan_id"))
                    and rewards["plan_id"] > 0)
    if card_type == 3:
        transfer = _gift_cond_num(rewards, "transfer_enable")
        return not (
            (transfer is not None and transfer > 0)
            or (_gift_is_int(rewards.get("balance"))
                and rewards["balance"] > 0)
            or (_gift_is_int(rewards.get("plan_id"))
                and rewards["plan_id"] > 0)
            or (_gift_is_int(rewards.get("expire_days"))
                and rewards["expire_days"] > 0)
            or has_pool)
    if card_type == 4:
        return not (rewards.get("reset_traffic") is True
                    or rewards.get("reset_package") is True)
    return True


def _de_bool_mirror(value, present):
    """Mirror of de_bool + default_true (ops_cli.rs)."""
    if not present:
        return True
    if isinstance(value, bool):
        return value
    if isinstance(value, int):
        return value != 0
    if isinstance(value, str):
        return _ascii_lower(_rust_trim(value)) in ("true", "1", "yes")  # D15-P2-3
    return False


def _mirror_gift_template_row(out, row):
    """Round-11 D11-P2-1: status de_bool/default + import-disable
    mirror. `row` is the raw bundle row (status presence and
    shape live there; transform's bool() coercion loses both)."""
    for field in ("conditions", "rewards", "limits", "special_config"):
        if out.get(field) is not None:
            out[field] = _mirror_gift_integers(_json_or_none(out[field]))
    if out.get("rewards") is None:
        out["rewards"] = {}
    raw_status = row.get("status") if isinstance(row, dict) else None
    out["status"] = _de_bool_mirror(raw_status, raw_status is not None
                                    or (isinstance(row, dict)
                                        and "status" in row))
    if _gift_template_invalid(out):
        out["status"] = False
    return out


def _mirror_coupon_row(out):
    """Round-10 A10-P2-5 mirror: out-of-generation-range coupons
    import disabled, percent clamped to 100."""
    value = out.get("value")
    ctype = out.get("type")
    invalid = False
    if isinstance(value, int) and not isinstance(value, bool):
        if ctype == 1:
            invalid = value <= 0
        elif ctype == 2:
            invalid = not (1 <= value <= 100)
            out["value"] = max(0, min(100, value))
        else:
            invalid = True
    for key in ("limit_use", "limit_use_with_user"):
        v = out.get(key)
        if isinstance(v, int) and v < 0:
            invalid = True
    started, ended = out.get("started_at"), out.get("ended_at")
    if isinstance(started, int) and isinstance(ended, int) \
            and started > ended:
        invalid = True
    # Round-11 D11-P2-2: a null end imports as NOW() (ts_or_now)
    # and the window check uses that value; approximate import
    # time with verify time. The stored NOW() itself is blanked
    # in _adjust_target_rows, like created_at.
    import time as _time
    now_ts = int(_time.time())
    if started is None and isinstance(ended, int) and now_ts > ended:
        invalid = True
    if ended is None and isinstance(started, int) and started > now_ts:
        invalid = True
    if invalid:
        out["show"] = False
    elif out.get("show") is None:
        out["show"] = False
    return out


def _serde_compact_json_round20(value):
    """Round-20 D20-P2-1: serde_json::to_string compact form
    (ryu floats, serde-width integers already normalized)."""
    if value is None or isinstance(value, bool):
        return json.dumps(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, (int, float)):
        if isinstance(value, float) and not math.isfinite(value):
            return "null"  # serde Value::from(inf/nan) is Null
        return _rust_number_str(value)
    if isinstance(value, list):
        return "[" + ",".join(
            _serde_compact_json_round20(v) for v in value) + "]"
    if isinstance(value, dict):
        return "{" + ",".join(
            json.dumps(str(k), ensure_ascii=False) + ":"
            + _serde_compact_json_round20(v)
            for k, v in value.items()) + "}"
    return json.dumps(str(value), ensure_ascii=False)


def _rust_number_str(v):
    """serde_json Number display for a Python int/float."""
    if isinstance(v, int) and not isinstance(v, bool):
        # Round-20 D20-P2-1: outside [i64::MIN, u64::MAX] the
        # importer holds an f64 and displays ryu form
        # (99999999999999999999 -> "1e20"); verbatim str(v)
        # false-redded tags/port/settings.
        if _I64_MIN_ROUND18 <= v <= 2 ** 64 - 1:
            return str(v)
        try:
            as_float = float(v)
        except OverflowError:
            return str(v)
        if not math.isfinite(as_float):
            return str(v)
        return _ryu_format_float(as_float)
    # Round-18 D18-P2-1: non-finite floats have no serde
    # Number form; never crash on int(inf)/int(nan).
    if not math.isfinite(v):
        return repr(v)
    # Round-19 D19-P2-1: exponent forms must match serde/ryu
    # (1e16, 1e-7, 0.00001), not Python repr (1e+16, 1e-07,
    # 1e-05) -- tags/port false-red otherwise.
    return _ryu_format_float(v)


def _reject_json_constant_round18(name):
    # Round-18 D18-P2-1: serde_json rejects NaN/Infinity
    # constants; Python json.loads accepts them by default.
    raise ValueError(f"non-JSON constant {name}")


def _finite_json_float_round18(text):
    value = float(text)
    if not math.isfinite(value):
        # e.g. 1e999: serde_json reports number out of range.
        raise ValueError(f"non-finite JSON number {text}")
    return value


def _parse_int_serde_round20(text):
    # Round-20 D20-P2-1 (`round20_parse_int`): serde_json
    # integers outside [i64::MIN, u64::MAX] become f64, and
    # beyond f64 range the parse fails ("number out of
    # range"). Python's arbitrary-precision int accepted
    # 10^400 and the normalizer then crashed on float().
    # Round-21: never int() a multi-thousand-digit literal.
    if len(text.lstrip("-")) > 400:
        raise ValueError(f"integer out of range {text[:32]}...")
    value = int(text)
    if _I64_MIN_ROUND18 <= value <= 2 ** 64 - 1:
        return value
    as_float = float(text)
    if not math.isfinite(as_float):
        raise ValueError(f"integer out of range {text[:32]}...")
    return as_float


def _reject_lone_surrogates_round23(text):
    i = 0
    in_str = False
    while i < len(text):
        ch = text[i]
        if not in_str:
            if ch == '"':
                in_str = True
            i += 1
            continue
        if ch == '"':
            in_str = False
            i += 1
            continue
        if ch == "\\" and i + 1 < len(text):
            if text[i + 1] == "u" and i + 6 <= len(text):
                try:
                    code = int(text[i + 2:i + 6], 16)
                except ValueError:
                    i += 2
                    continue
                if 0xD800 <= code <= 0xDBFF:
                    nxt = text[i + 6:i + 12]
                    if len(nxt) == 6 and nxt[:2] == "\\u":
                        try:
                            low = int(nxt[2:], 16)
                        except ValueError:
                            low = -1
                        if 0xDC00 <= low <= 0xDFFF:
                            i += 12
                            continue
                    raise ValueError("lone high surrogate in JSON string")
                if 0xDC00 <= code <= 0xDFFF:
                    raise ValueError("lone low surrogate in JSON string")
                i += 6
                continue
            i += 2
            continue
        if 0xD800 <= ord(ch) <= 0xDFFF:
            raise ValueError("lone surrogate in JSON string")
        i += 1


class _DupDictRound28(dict):
    """Round-28 D28-P2-8 (`round28_dup_key_narrow`): JSON object
    retaining duplicate-key names so load can reject only the
    struct-field duplicates serde rejects, while map/Value/
    unknown-field duplicates keep last-wins semantics."""
    __slots__ = ("_dups",)


def _dup_keys_round28(value):
    return list(getattr(value, "_dups", ()) or ())


def _reject_dup_fields_round28(value, known, where):
    bad = sorted(set(_dup_keys_round28(value)) & set(known))
    if bad:
        raise ValueError(
            f"duplicate JSON key(s) {bad} in {where}")


_MANIFEST_TOP_ROUND28 = {
    "bundle_format_version", "tool", "tool_version",
    "exported_at", "source", "retention",
    "retention_cutoffs", "bundle_json_sha256", "kinds",
    "files", "quarantine", "warnings", "warning_examples",
    "extra_counts", "rewrites", "orphans",
    "dropped_other_rows", "admin_override",
    "dropped_tables", "skipped_tables", "unmapped_tables",
    "schema_notes", "resumed_from", "orphan_plan_orders",
    "sentinel_plan", "hidden_plans", "dropped", "source_db",
    "exporter", "panel_tz",
    "_resume_quarantine_subscribe_dropped", "previous_kinds",
}
_KIND_META_ROUND28 = {
    "source", "exported", "quarantined",
    "dropped_retention", "dropped_other", "malformed",
    "resumed", "merged", "latest_run", "aggregation",
    "file", "files", "rows_in_bundle_json", "min_id",
    "max_id", "source_money", "source_money_unparseable",
    "count", "sha256", "hash_fields", "money_columns",
    "chunk_hashes", "chunk_size",
}


def _validate_dup_keys_round28(value, mode):
    if mode == "manifest" and isinstance(value, dict):
        _reject_dup_fields_round28(
            value, _MANIFEST_TOP_ROUND28, "manifest")
        kinds = value.get("kinds")
        if isinstance(kinds, dict):
            for kind, meta in kinds.items():
                if isinstance(meta, dict):
                    _reject_dup_fields_round28(
                        meta, _KIND_META_ROUND28,
                        f"manifest kinds.{kind}")
        files = value.get("files")
        if isinstance(files, list):
            for entry in files:
                if isinstance(entry, dict):
                    _reject_dup_fields_round28(
                        entry,
                        {"kind", "path", "rows", "sha256",
                         "min_id", "max_id"},
                        "manifest files[] entry")
        quarantine = value.get("quarantine")
        if isinstance(quarantine, dict):
            _reject_dup_fields_round28(
                quarantine,
                {"count", "files", "file", "sha256",
                 "reasons"},
                "manifest quarantine")
    elif mode == "bundle" and isinstance(value, dict):
        known = {
            spec.get("bundle_key", kind)
            for kind, spec in KIND_SPECS.items()}
        known |= {"settings_meta", "plugins",
                  "retention_cutoffs", "exported_at_epoch"}
        _reject_dup_fields_round28(value, known, "bundle")
        meta = value.get("settings_meta")
        if isinstance(meta, dict):
            for name, entry in meta.items():
                if isinstance(entry, dict):
                    _reject_dup_fields_round28(
                        entry, {"group", "type"},
                        f"settings_meta[{name!r}]")
        for kind, spec in KIND_SPECS.items():
            if kind == "settings":
                continue
            rows = value.get(spec.get("bundle_key", kind))
            if not isinstance(rows, list):
                continue
            schema = globals().get(
                "_ROW_SCHEMA_ROUND25", {}).get(kind)
            fields = set(schema[0]) if schema else {
                name for name, _col, _typ in spec["fields"]}
            # Legacy bundle-only spellings the importer struct
            # also knows.
            fields |= {"month_price", "quarter_price",
                       "half_year_price", "year_price",
                       "two_year_price", "three_year_price",
                       "onetime_price", "reset_price",
                       "password", "password_algo",
                       "password_salt", "rate", "server_rate",
                       "cpu", "multiplier_applied",
                       "refund_amount", "manual_paid",
                       "coupon_limit_deducted",
                       "is_legacy_duplicate"}
            for row in rows:
                if isinstance(row, dict):
                    _reject_dup_fields_round28(
                        row, fields, f"bundle {kind} row")
    elif mode == "quarantine" and isinstance(value, dict):
        _reject_dup_fields_round28(
            value, {"kind", "source_id", "reason", "row"},
            "quarantine row")


def _loads_serde_round18(text, reject_duplicates_round25=False,
                        dup_mode_round28=None):
    # Round-20 D20-P2-1: serde_json recursion limit is 128;
    # deeper nesting is a clean parse rejection there, while
    # Python recursed to RecursionError (uncaught crash).
    # Pre-scan bracket depth outside strings.
    depth = 0
    in_str = False
    escaped = False
    for ch in text:
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
        elif ch == '"':
            in_str = True
        elif ch in "[{":
            depth += 1
            if depth > 128:
                raise ValueError("JSON nesting deeper than serde limit 128")
        elif ch in "]}":
            depth -= 1
    # Round-23 D23-P2-1 (`round23_verify_coverage`):
    # serde_json rejects lone-surrogate \u escapes; Python
    # accepts them and later encode/hash crashes.
    _reject_lone_surrogates_round23(text)
    # Round-25 D25-P2-1 (`round25_verify_importer_parity`):
    # serde struct parsing aborts on duplicate struct keys.
    # Round-28 D28-P2-8 (`round28_dup_key_narrow`): that
    # rejection is field-scoped -- maps, Value subtrees and
    # unknown fields are last-wins in the importer, so a
    # blanket all-levels rejection false-redded legal
    # bundles (settings map, warnings map, row unknown
    # fields). Record duplicates, then validate by context.
    # Chunk rows are NOT checked: the importer parses them
    # to serde_json::Value first (last wins).
    def _dup_pairs(pairs):
        out = _DupDictRound28()
        dups = []
        for k, v in pairs:
            if k in out and k not in dups:
                dups.append(k)
            out[k] = v
        out._dups = dups
        return out
    try:
        value = json.loads(
            text,
            parse_constant=_reject_json_constant_round18,
            parse_float=_finite_json_float_round18,
            parse_int=_parse_int_serde_round20,
            object_pairs_hook=(_dup_pairs
                               if reject_duplicates_round25
                               or dup_mode_round28
                               else None),
        )
        if dup_mode_round28:
            _validate_dup_keys_round28(
                value, dup_mode_round28)
        elif reject_duplicates_round25:
            # Legacy direct callers keep the old strict form.
            def _walk(v):
                if isinstance(v, dict):
                    if _dup_keys_round28(v):
                        raise ValueError(
                            "duplicate JSON key "
                            f"{_dup_keys_round28(v)[0]!r}")
                    for item in v.values():
                        _walk(item)
                elif isinstance(v, list):
                    for item in v:
                        _walk(item)
            _walk(value)
        return value
    except RecursionError:
        raise ValueError("JSON nesting too deep")


_I64_MIN_ROUND18 = -(2 ** 63)
_I64_MAX_ROUND18 = 2 ** 63 - 1


def _serde_number_normalize_round19(value, _depth=0):
    """Round-19 D19-P2-1: mirror serde_json number widths
    recursively. Integers outside [i64::MIN, u64::MAX] are
    f64 in serde (99999999999999999999 -> 1e20, stored in
    jsonb as the exact integer 100000000000000000000);
    integral floats >= 1e16 likewise land in jsonb as exact
    integers. Non-finite floats raise ValueError (serde
    rejects them). Bools pass through (bool is int here)."""
    if isinstance(value, bool) or value is None \
            or isinstance(value, str):
        return value
    if isinstance(value, int):
        if _I64_MIN_ROUND18 <= value <= 2 ** 64 - 1:
            return value
        # Round-20 D20-P2-1: float(10**400) raises
        # OverflowError, which callers do not catch -- the
        # serde verdict is a parse rejection (ValueError).
        try:
            as_float = float(value)
        except OverflowError:
            raise ValueError("integer out of f64 range")
        if not math.isfinite(as_float):
            raise ValueError("integer out of f64 range")
        return int(as_float)
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError("non-finite number")
        if value == int(value) and abs(value) >= 1e16:
            return int(value)
        return value
    # Round-20 D20-P2-1: programmatic/target-side structures
    # deeper than the serde parse limit must not recurse to
    # RecursionError; callers treat ValueError as rejection.
    if _depth > 512:
        raise ValueError("JSON nesting too deep")
    if isinstance(value, list):
        return [_serde_number_normalize_round19(v, _depth + 1)
                for v in value]
    if isinstance(value, dict):
        return {k: _serde_number_normalize_round19(v, _depth + 1)
                for k, v in value.items()}
    return value


def _normalize_json_array_values(v):
    """Mirror normalize_json_array_values (ops_cli.rs)."""
    if isinstance(v, list):
        try:
            return _serde_number_normalize_round19(list(v))
        except ValueError:
            return []
    if isinstance(v, str):
        try:
            parsed = _loads_serde_round18(v)
        except ValueError:
            return []
        if not isinstance(parsed, list):
            return []
        try:
            return _serde_number_normalize_round19(parsed)
        except ValueError:
            return []
    return []


def _normalize_json_i64_vec(v):
    """Mirror normalize_json_i64_vec (ops_cli.rs)."""
    if isinstance(v, list):
        out = []
        for item in v:
            if isinstance(item, bool):
                continue
            if isinstance(item, int):
                # Round-18 D18-P2-1: serde as_i64 drops
                # out-of-i64-range integers; Python int is
                # unbounded and kept them (false red).
                if _I64_MIN_ROUND18 <= item <= _I64_MAX_ROUND18:
                    out.append(item)
            elif isinstance(item, float) and math.isfinite(item) \
                    and item == int(item):
                # serde as_i64: only integral JSON numbers that
                # were written without fraction/exponent count;
                # Python cannot tell 1.0 from 1 after json.loads
                # for chunked rows -- bundle ints stay int.
                continue
            elif isinstance(item, str):
                # Round-21 (`round21_verify_dirty_shapes`):
                # over-long digit string dropped like any
                # i64 parse failure in the importer.
                value = _parse_i64_str_round21(_rust_trim(item))
                if value is not None:
                    out.append(value)
        return out
    if isinstance(v, str):
        try:
            parsed = _loads_serde_round18(v)
        except ValueError:
            return []
        return _normalize_json_i64_vec(parsed)
    return []


def _normalize_json_string_vec(v):
    """Mirror normalize_json_string_vec (ops_cli.rs)."""
    if isinstance(v, list):
        out = []
        for item in v:
            if isinstance(item, str):
                out.append(item)
            elif isinstance(item, bool):
                continue
            elif isinstance(item, (int, float)):
                out.append(_rust_number_str(item))
        return out
    if isinstance(v, str):
        try:
            parsed = _loads_serde_round18(v)
        except ValueError:
            return []
        if isinstance(parsed, list) and all(
                isinstance(x, str) for x in parsed):
            return list(parsed)
        return []
    return []


# Round-21 D21-P2-1 (`round21_verify_dirty_shapes`): the four
# special-semantics JSON fields whose importer transform is NOT
# generic nullable JSON. The round-20 generic chunked
# normalization covered them with _json_or_none and false-redded
# dirty shapes the importer stores differently.
_PERIOD_MAP_ROUND21 = {
    "month_price": "monthly", "quarter_price": "quarterly",
    "half_year_price": "half_yearly", "year_price": "yearly",
    "two_year_price": "two_yearly", "three_year_price": "three_yearly",
    "onetime_price": "onetime", "reset_price": "reset_traffic",
}
_NEW_PERIODS_ROUND21 = {
    "monthly", "quarterly", "half_yearly", "yearly", "two_yearly",
    "three_yearly", "onetime", "reset_traffic",
}


def _mirror_limit_plan_ids_round21(v):
    """coupons.limit_plan_ids: normalize_json_nullable then
    normalize_json_i64_vec; null stays None (.map semantics)."""
    if v is None:
        return None
    return _normalize_json_i64_vec(_json_or_none(v))


def _mirror_limit_period_round21(v):
    """coupons.limit_period: null stays None; else
    normalize_period_list (string elements only, legacy period
    names mapped, unknown kept verbatim)."""
    if v is None:
        return None
    if isinstance(v, list):
        items = [x for x in v if isinstance(x, str)]
    elif isinstance(v, str):
        try:
            parsed = _loads_serde_round18(v)
        except ValueError:
            parsed = None
        items = list(parsed) if isinstance(parsed, list) and all(
            isinstance(x, str) for x in parsed) else []
    else:
        items = []
    out = []
    for item in items:
        # Round-22 D22-P2-1 (`round22_verify_manifest_shapes`):
        # Rust trim, not Python strip -- Python also eats
        # \x1c-\x1f, which the importer keeps, false-redding
        # the hash for "\x1cmonthly\x1c".
        t = _rust_trim(item)
        if t in _NEW_PERIODS_ROUND21:
            out.append(t)
        elif t in _PERIOD_MAP_ROUND21:
            out.append(_PERIOD_MAP_ROUND21[t])
        else:
            out.append(item)
    return out


def _mirror_abilities_round21(v):
    """access_tokens.abilities: null/missing -> ["*"] (Sanctum
    default), array kept, anything else -> []. A JSON-encoded
    string goes through normalize_json_nullable first."""
    parsed = _json_or_none(v)
    if parsed is None:
        return ["*"]
    if isinstance(parsed, list):
        return parsed
    return []


def _mirror_route_match_round21(v):
    """server_routes.match: normalize_json_nullable with
    null -> []."""
    parsed = _json_or_none(v)
    return [] if parsed is None else parsed


_SPECIAL_JSON_MIRRORS_ROUND21 = {
    ("coupons", "limit_plan_ids"): _mirror_limit_plan_ids_round21,
    ("coupons", "limit_period"): _mirror_limit_period_round21,
    ("access_tokens", "abilities"): _mirror_abilities_round21,
    ("server_routes", "match"): _mirror_route_match_round21,
}


def _mirror_server_row_round16(out, raw_type, rate, rate_bps):
    """Round-16 D16-P2-4 (`round16_chunked_servers_mirror`):
    ONE server-row mirror shared by transform_v1_row and the
    chunked _normalize_v2_rows path, so the two cannot drift
    again (type canonical, code blank->NULL, rate clamp, port
    string, show/enabled defaults, shapes, mux)."""
    out["rate_bps"] = parse_rate_to_bps(rate, rate_bps)
    if isinstance(out.get("type"), str):
        _ty = _ascii_lower(_rust_trim(out["type"]))
        out["type"] = {"hysteria2": "hysteria",
                       "v2ray": "vmess"}.get(_ty, _ty)
    if isinstance(out.get("code"), str) and not _rust_trim(out["code"]):
        out["code"] = None
    if out.get("code") == "":
        out["code"] = None
    # Round-17 D17-P2-2 (`round17_server_mirror_defaults`):
    # importer normalization for the remaining server fields
    # (ops_cli.rs): port non-string/number -> "443" (bool too),
    # group_ids/route_ids/tags vector normalization,
    # protocol_settings null -> {}, rate_time_enable null ->
    # False, u/d null -> 0. Missing (chunked) == null.
    port = out.get("port")
    if isinstance(port, str):
        pass
    elif isinstance(port, bool) or port is None:
        out["port"] = "443"
    elif isinstance(port, (int, float)):
        out["port"] = _rust_number_str(port)
    else:
        out["port"] = "443"
    out["group_ids"] = _normalize_json_array_values(out.get("group_ids"))
    out["route_ids"] = _normalize_json_i64_vec(out.get("route_ids"))
    out["tags"] = _normalize_json_string_vec(out.get("tags"))
    if out.get("protocol_settings") is None:
        out["protocol_settings"] = {}
    if out.get("rate_time_enable") is None:
        out["rate_time_enable"] = False
    if out.get("u") is None:
        out["u"] = 0
    if out.get("d") is None:
        out["d"] = 0
    if out.get("show") is None:
        out["show"] = True
    if out.get("enabled") is None:
        out["enabled"] = True
    _sanitize_shapes(out)
    if isinstance(out.get("protocol_settings"), dict):
        _sanitize_mux(raw_type, out["protocol_settings"])
    return out


def transform_v1_row(kind, row):
    """Return a copy of a v1 bundle row with PG-ready values, keyed by the
    bundle field names the hash spec uses. Unknown fields are dropped
    (the importer ignores them too)."""
    # Round-21 D21-P2-1 (`round21_verify_dirty_shapes`): a
    # non-object row crashed row.get with AttributeError (no
    # conclusion); the importer serde Vec<Row> rejects it
    # cleanly, so verify raises BundleError the same way.
    if kind != "settings" and not isinstance(row, dict):
        raise BundleError(
            f"{kind} row must be a JSON object, "
            f"got {type(row).__name__}")
    spec = KIND_SPECS[kind]
    out = {}
    if kind == "settings":
        # Bundle form is a dict name -> value, handled by the loader.
        return row
    for name, _col, typ in spec["fields"]:
        v = row.get(name)
        if typ == "ts":
            # created_at/updated_at fall back to NOW() in the importer when
            # absent; the verifier cannot predict NOW(), so a missing
            # timestamp on those two columns is excluded from the hash by
            # leaving it None here AND on the target side -- see the note
            # in verify_target(): such rows are hash-compared with both
            # timestamps blanked. A present timestamp is compared exactly.
            out[name] = ts_or_none(v)
        elif typ == "json":
            # Round-20 D20-P2-1: plans/notices tags go through
            # the importer's normalize_json_string_vec (number
            # elements -> ryu strings: [1e16] -> ["1e16"]);
            # _json_or_none turned them into exact integers
            # first and the hash false-redded. Servers tags
            # already mirror in _mirror_server_row_round16.
            if name == "tags" and kind in ("plans", "notices"):
                out[name] = _normalize_json_string_vec(v)
            elif (kind, name) in _SPECIAL_JSON_MIRRORS_ROUND21:
                out[name] = _SPECIAL_JSON_MIRRORS_ROUND21[(kind, name)](v)
            else:
                out[name] = _json_or_none(v)
        elif typ == "bool":
            out[name] = None if v is None else bool(v)
        elif typ == "int":
            out[name] = _int_or_none(v)
        else:
            out[name] = v
    if kind == "plans":
        out["transfer_enable"] = plan_transfer_to_bytes(row.get("transfer_enable"))
        # Legacy per-period columns -> prices map; explicit map wins per key.
        prices = {}
        legacy = {
            "month_price": "monthly", "quarter_price": "quarterly",
            "half_year_price": "half_yearly", "year_price": "yearly",
            "two_year_price": "two_yearly", "three_year_price": "three_yearly",
            "onetime_price": "onetime", "reset_price": "reset_traffic",
        }
        for col, key in legacy.items():
            if row.get(col) is not None:
                prices[key] = row[col]
        explicit = row.get("prices")
        if isinstance(explicit, str):
            try:
                explicit = _loads_serde_round18(explicit)
            except ValueError:
                explicit = None
        if isinstance(explicit, dict):
            prices.update(explicit)
        try:
            out["prices"] = _serde_number_normalize_round19(prices)
        except ValueError:
            out["prices"] = prices
        # Round-10 C10-P1-2 mirror: negative limit scrub.
        for field in ("speed_limit", "device_limit"):
            if isinstance(out.get(field), int) and out[field] < 0:
                out[field] = None
        if isinstance(out.get("capacity_limit"), int) \
                and out["capacity_limit"] < 0:
            out["capacity_limit"] = 0
        for flag in ("show", "sell", "renew"):
            if out.get(flag) is None:
                out[flag] = True
    elif kind == "servers":
        _mirror_server_row_round16(
            out, row.get("type"), row.get("rate"), row.get("rate_bps"))
        # machine_id dangling -> NULL is target-dependent; the bundle-side
        # hash keeps the bundle value and the target-side comparison skips
        # rows the importer reports as skipped (see verify_target()).
    elif kind == "users":
        out["last_login_ip"] = ip_int_to_dotted(row.get("last_login_ip"))
        # Round-20 D20-P2-1: dirty telegram_id type kept
        # verbatim by _int_or_none crashed `<= 0`.
        if isinstance(out.get("telegram_id"), int) \
                and out["telegram_id"] <= 0:
            out["telegram_id"] = None
        # Round-11 D11-P2-3 mirror: negative user limits -> NULL.
        for field in ("speed_limit", "device_limit"):
            if isinstance(out.get(field), int) and out[field] < 0:
                out[field] = None
        out["discount"] = _clamp_or_none(out.get("discount"), 0, 100)
        out["commission_rate"] = _clamp_or_none(
            out.get("commission_rate"), 0, 100)
        for flag, default in (("commission_auto_check", True),
                              ("remind_expire", True),
                              ("remind_traffic", True)):
            if out.get(flag) is None:
                out[flag] = default
        for flag in ("banned", "is_admin", "is_staff"):
            if out.get(flag) is None:
                out[flag] = False
        if out.get("commission_type") is None:
            out["commission_type"] = 0
        if out.get("online_count") is None:
            out["online_count"] = 0
        if out.get("reset_count") is None:
            out["reset_count"] = 0
        for field in ("balance_debt", "commission_debt",
                      "traffic_remainder_u", "traffic_remainder_d",
                      "online_count_version"):
            if out.get(field) is None:
                out[field] = 0
    elif kind == "payments":
        _mirror_payment_row(out, row)
    elif kind == "coupons":
        _mirror_coupon_row(out)
    elif kind == "gift_card_templates":
        _mirror_gift_template_row(out, row)
    elif kind == "orders":
        # Round-29 D29-P2-3: derived, supplied value ignored.
        out["manual_paid"] = _is_manual_callback(row.get("callback_no"))
    return out


# ---------------------------------------------------------------------------
# Manifest normalization (WS2 Step 2c).
#
# The contract is the exporter's v2 shape (see the module docstring):
# top-level `files[]`, per-kind `exported` + `files` (or `file` +
# `rows_in_bundle_json` for bundle.json kinds), `quarantine.{count,files,
# reasons}`, `orphans.orders_missing_plan`, `retention` day counts.
# Step 4-era manifests (per-kind `file`/`count`/`sha256`/`chunk_hashes`,
# `quarantine.{file,sha256}`, `orphan_plan_orders`, `retention_cutoffs`,
# `hidden_plans`, `dropped`) are normalized into the same internal form
# so every check below only ever sees one shape. The shape actually seen
# is recorded as `manifest.shape` ("exporter-v2" or "step4-schema") and
# reported by check_manifest_integrity -- the tolerance is explicit, not
# silent. Unknown fields pass through untouched.
# ---------------------------------------------------------------------------

TALLY_FIELDS = ("source", "exported", "quarantined", "dropped_retention",
                "dropped_other", "malformed", "resumed", "merged")


# Round-22 D22-P2-1 (`round22_verify_manifest_shapes`):
# manifest container/field shapes are validated at the
# normalize/load boundary (BundleError = clean rejection)
# and again defensively in check_* (recorded fail), so a
# dirty/hand-made manifest always yields a conclusion
# instead of a traceback. The 663-combination fuzz that
# found 183 crashes is in test_verify.py.
def _is_nonneg_int_round22(v):
    return isinstance(v, int) and not isinstance(v, bool) and v >= 0


def _is_int_round22(v):
    return isinstance(v, int) and not isinstance(v, bool)


def _str_list_round22(v, what):
    if v is None:
        return []
    if not isinstance(v, list) or not all(isinstance(x, str) for x in v):
        raise BundleError(f"manifest {what} must be a list of strings")
    return list(v)


def _normalize_kind_meta(kind, meta):
    """One manifest.kinds entry -> internal form. `count` is the rows the
    bundle holds for the kind (exporter `exported`, Step 4 `count`);
    `files` is the ordered list of chunk files for the kind (`bundle.json`
    kinds: ["bundle.json"]); `tallies` is the per-kind reconciliation
    tallies, or None when the manifest shape carries none."""
    if meta is None:
        meta = {}
    if not isinstance(meta, dict):
        raise BundleError(
            f"manifest kinds.{kind} must be a JSON object, "
            f"got {type(meta).__name__}")
    meta = dict(meta)
    # Round-26 D26-P2-1 (`round26_verify_importer_parity8`):
    # unknown kind-entry keys (rows/data/...) declared data
    # nobody imported or verified; exported+count both
    # present with different values read as different totals
    # on the two sides (verify took exported, importer
    # aborts on any positive count for drop kinds).
    _known_meta = {
        "source", "exported", "quarantined",
        "dropped_retention", "dropped_other", "malformed",
        "resumed", "merged", "latest_run", "aggregation",
        "file", "files", "rows_in_bundle_json", "min_id",
        "max_id", "source_money",
        "source_money_unparseable", "count", "sha256",
        "hash_fields", "money_columns", "chunk_hashes",
        "chunk_size",
    }
    _unknown = sorted(set(meta) - _known_meta)
    if _unknown:
        raise BundleError(
            f"manifest kinds.{kind} carries unknown "
            f"field(s) {_unknown}; declared data there "
            "would be silently dropped")
    _exp, _cnt = meta.get("exported"), meta.get("count")
    if _exp is not None and _cnt is not None and _exp != _cnt:
        raise BundleError(
            f"manifest kinds.{kind} declares exported="
            f"{_exp!r} and count={_cnt!r}; the two totals "
            "disagree")
    files = meta.get("files")
    if files is None:
        single = meta.get("file")
        if single is not None and not isinstance(single, str):
            raise BundleError(
                f"manifest kinds.{kind}.file must be a string")
        files = [single] if single else []
    else:
        files = _str_list_round22(files, f"kinds.{kind}.files")
    # Round-27 D27-P2-1 (`round27_verify_importer_parity9`):
    # singular `file` beside a `files` list is a double
    # declaration. Importer derives/checks both and aborts
    # on duplicate/divergent paths; verify used to prefer
    # `files` and silently drop `file`. One spelling only
    # Identical single-path double spelling is the
    # exporter/fixture shape and stays legal; divergent
    # or multi-file double declarations reject.
    _single = meta.get("file")
    if _single is not None and files and files != [_single]:
        raise BundleError(
            f"manifest kinds.{kind} declares both file="
            f"{_single!r} and files={files!r}; one declaration "
            "spelling only")
    if len(files) != len(set(files)):
        raise BundleError(
            f"manifest kinds.{kind}.files lists a path twice: "
            f"{files!r}")
    count = meta.get("exported")
    if count is None:
        count = meta.get("count")
    tallies = None
    if any(f in meta for f in TALLY_FIELDS):
        tallies = {f: meta.get(f, 0) for f in TALLY_FIELDS}
        tallies["_missing"] = [f for f in TALLY_FIELDS if f not in meta]
    # Round-28 D28-P2-6 (`round28_manifest_subobjects`):
    # declared sub-objects are shape-checked, not ignored.
    # latest_run/aggregation/source_money garbage used to
    # pass verify while declaring data nobody reconciled.
    latest = meta.get("latest_run")
    latest_tallies = None
    if latest is not None:
        if not isinstance(latest, dict):
            raise BundleError(
                f"manifest kinds.{kind}.latest_run must be "
                "a JSON object")
        _unknown_latest = sorted(set(latest) - set(TALLY_FIELDS))
        if _unknown_latest:
            raise BundleError(
                f"manifest kinds.{kind}.latest_run carries "
                f"unknown field(s) {_unknown_latest}")
        for _f, _v in latest.items():
            if not _is_nonneg_int_round22(_v):
                raise BundleError(
                    f"manifest kinds.{kind}.latest_run.{_f} "
                    "must be a non-negative integer")
        if latest:
            latest_tallies = {
                f: latest.get(f, 0) for f in TALLY_FIELDS}
            _accounted = sum(
                latest_tallies[f] for f in TALLY_FIELDS
                if f != "source")
            if "source" in latest and \
                    latest_tallies["source"] != _accounted:
                raise BundleError(
                    f"manifest kinds.{kind}.latest_run "
                    "tallies do not reconcile: "
                    f"source={latest_tallies['source']} "
                    f"accounted={_accounted}")
    _agg = meta.get("aggregation")
    if _agg is not None:
        _agg_fields = {
            "input_rows", "output_rows", "merged", "groups",
            "input_u", "input_d", "output_u", "output_d",
            "max_group_rows"}
        if not isinstance(_agg, dict):
            raise BundleError(
                f"manifest kinds.{kind}.aggregation must "
                "be a JSON object")
        _unknown_agg = sorted(set(_agg) - _agg_fields)
        if _unknown_agg:
            raise BundleError(
                f"manifest kinds.{kind}.aggregation "
                f"carries unknown field(s) {_unknown_agg}")
        for _f, _v in _agg.items():
            if not _is_nonneg_int_round22(_v):
                raise BundleError(
                    f"manifest kinds.{kind}.aggregation."
                    f"{_f} must be a non-negative integer")
    _sm = meta.get("source_money")
    if _sm is not None:
        if not isinstance(_sm, dict):
            raise BundleError(
                f"manifest kinds.{kind}.source_money must "
                "be a JSON object")
        for _k, _v in _sm.items():
            if not isinstance(_k, str) or not _k.startswith(
                    "prices.") or len(_k) <= len("prices."):
                raise BundleError(
                    f"manifest kinds.{kind}.source_money "
                    f"key {_k!r} is not prices.<period>")
            if not _is_int_round22(_v):
                raise BundleError(
                    f"manifest kinds.{kind}.source_money."
                    f"{_k} must be integer cents")
    _smu = meta.get("source_money_unparseable")
    if _smu is not None and not _is_nonneg_int_round22(_smu):
        raise BundleError(
            f"manifest kinds.{kind}."
            "source_money_unparseable must be a "
            "non-negative integer")
    return {
        "count": count,
        "files": files,
        "file": meta.get("file"),
        "sha256": meta.get("sha256"),
        "min_id": meta.get("min_id"),
        "max_id": meta.get("max_id"),
        "hash_fields": meta.get("hash_fields"),
        "money_columns": meta.get("money_columns"),
        "chunk_hashes": meta.get("chunk_hashes"),
        "chunk_size": meta.get("chunk_size"),
        "rows_in_bundle_json": meta.get("rows_in_bundle_json"),
        "source_money": meta.get("source_money"),
        "source_money_unparseable": meta.get("source_money_unparseable", 0),
        "aggregation": meta.get("aggregation"),
        "tallies": tallies,
        "latest_run": latest_tallies,
    }


def _normalize_quarantine(q):
    if q is None:
        q = {}
    if not isinstance(q, dict):
        raise BundleError(
            f"manifest quarantine must be a JSON object, "
            f"got {type(q).__name__}")
    q = dict(q)
    # Round-27 D27-P2-1 (`round27_verify_importer_parity9`)
    _unknown_q = sorted(set(q) - {"count", "files", "file",
                                  "sha256", "reasons"})
    if _unknown_q:
        raise BundleError(
            f"manifest quarantine carries unknown field(s) "
            f"{_unknown_q}; declared data there would be "
            "silently dropped")
    files = q.get("files")
    if files is None:
        single = q.get("file")
        if single is not None and not isinstance(single, str):
            raise BundleError("manifest quarantine.file must be a string")
        files = [single] if single else []
    else:
        files = _str_list_round22(files, "quarantine.files")
    if q.get("file") is not None and files:
        raise BundleError(
            "manifest quarantine declares both file="
            f"{q.get('file')!r} and files={files!r}; one "
            "declaration spelling only")
    if len(files) != len(set(files)):
        raise BundleError(
            f"manifest quarantine.files lists a path twice: "
            f"{files!r}")
    _reasons_declared = "reasons" in q and q.get("reasons") is not None
    _reasons = q.get("reasons") or {}
    # Round-28 D28-P2-6 (`round28_quarantine_reconcile`):
    # declared reasons histogram must sum to count.
    # Step4 shape may omit reasons entirely.
    if _reasons_declared and isinstance(_reasons, dict) and all(
            _is_nonneg_int_round22(v)
            for v in _reasons.values()):
        _qcount = q.get("count", 0)
        if _is_nonneg_int_round22(_qcount) and \
                sum(_reasons.values()) != _qcount:
            raise BundleError(
                "manifest quarantine.reasons sum="
                f"{sum(_reasons.values())} but count="
                f"{_qcount}; histogram does not reconcile")
    return {
        "count": q.get("count", 0),
        "files": files,
        "file": q.get("file"),
        "sha256": q.get("sha256"),
        "reasons": _reasons,
        "_reasons_declared_round28": _reasons_declared,
    }


def _normalize_orphans(manifest):
    """-> {"orders_missing_plan": [{order_id, missing_plan_id}], ...}.
    Exporter spelling is `orphans.orders_missing_plan`; Step 4 spelling
    is top-level `orphan_plan_orders` with `old_plan_id`."""
    orphans = manifest.get("orphans")
    if orphans is not None and not isinstance(orphans, dict):
        raise BundleError("manifest orphans must be a JSON object")
    if isinstance(orphans, dict):
        _unknown_o = sorted(set(orphans) - {
            "orders_missing_plan",
            "orders_missing_user_quarantined"})
        if _unknown_o:
            raise BundleError(
                f"manifest orphans carries unknown field(s) "
                f"{_unknown_o}; declared data there would be "
                "silently dropped")
    # Round-28 D28-P2-6 (`round28_manifest_subobjects`):
    # orphan entries are declarations, not best-effort
    # hints -- non-object / missing order_id / unknown
    # keys reject instead of silently vanishing, and the
    # two spellings may not both declare rows (verify took
    # one, the importer took max length).
    _exporter_entries = None
    if isinstance(orphans, dict):
        _exporter_entries = orphans.get(
            "orders_missing_plan")
    _step4_entries = manifest.get("orphan_plan_orders")
    if isinstance(_exporter_entries, list) and \
            _exporter_entries and \
            isinstance(_step4_entries, list) and \
            _step4_entries:
        raise BundleError(
            "manifest declares orphan orders in both "
            "orphans.orders_missing_plan and "
            "orphan_plan_orders; one spelling only")
    entries = _exporter_entries
    if entries is None or entries == []:
        entries = _step4_entries if _step4_entries is not None else []
    if not isinstance(entries, list):
        raise BundleError(
            "manifest orphans.orders_missing_plan must be a list")
    norm = []
    for e in entries:
        if not isinstance(e, dict):
            raise BundleError(
                "manifest orphan entry must be a JSON "
                "object")
        _unknown_e = sorted(set(e) - {
            "order_id", "missing_plan_id", "old_plan_id"})
        if _unknown_e:
            raise BundleError(
                "manifest orphan entry carries unknown "
                f"field(s) {_unknown_e}")
        if not _is_int_round22(e.get("order_id")):
            raise BundleError(
                "manifest orphan entry has no integer "
                "order_id")
        for key in ("missing_plan_id", "old_plan_id"):
            if e.get(key) is not None and not _is_int_round22(e[key]):
                raise BundleError(f"manifest orphan entry {key} must be an integer")
        if {"missing_plan_id", "old_plan_id"} <= e.keys() and \
                e["missing_plan_id"] != e["old_plan_id"]:
            raise BundleError("manifest orphan entry declares conflicting original plans")
        missing = e.get("missing_plan_id", e.get("old_plan_id"))
        norm.append({"order_id": e.get("order_id"),
                     "missing_plan_id": missing})
    out = {"orders_missing_plan": norm}
    if isinstance(orphans, dict):
        extra = orphans.get("orders_missing_user_quarantined")
        if extra is not None and not isinstance(extra, list):
            raise BundleError(
                "manifest orphans.orders_missing_user_quarantined "
                "must be a list")
        if isinstance(extra, list) and any(
                not _is_int_round22(v) for v in extra):
            raise BundleError(
                "manifest orphans."
                "orders_missing_user_quarantined must be "
                "a list of integer order ids")
        out["orders_missing_user_quarantined"] = extra or []
    return out


def _manifest_shape(manifest):
    """'exporter-v2' when the manifest carries the exporter shape
    (top-level `files` array, or any kind with `exported`/`files`);
    otherwise 'step4-schema'."""
    if isinstance(manifest.get("files"), list):
        return "exporter-v2"
    kinds_meta = manifest.get("kinds", {}) or {}
    if not isinstance(kinds_meta, dict):
        return "step4-schema"
    for meta in kinds_meta.values():
        if isinstance(meta, dict) and ("exported" in meta
                                       or "files" in meta):
            return "exporter-v2"
    return "step4-schema"



def _check_manifest_subobjects_round28(manifest):
    """Round-28 D28-P2-6 (`round28_manifest_subobjects`):
    every declared manifest sub-object is shape-checked
    against the exporter form. Garbage declarations used
    to pass both sides unread."""
    def fail(msg):
        raise BundleError(f"manifest {msg}")

    def is_int(v):
        return _is_int_round22(v)

    def is_nonneg(v):
        return _is_nonneg_int_round22(v)

    def check_obj(key, known):
        v = manifest.get(key)
        if v is None:
            return None
        if not isinstance(v, dict):
            fail(f"{key} must be a JSON object")
        unknown = sorted(set(v) - set(known))
        if unknown:
            fail(f"{key} carries unknown field(s) {unknown}")
        return v

    # Round-30 D30-P2-4 (`round30_declaration_layer2`):
    # declaration strings must not carry NUL (iterative).
    _stack = [manifest]
    while _stack:
        _v = _stack.pop()
        if isinstance(_v, str):
            if "\x00" in _v:
                fail("declaration string contains NUL")
        elif isinstance(_v, dict):
            _stack.extend(_v.keys())
            _stack.extend(_v.values())
        elif isinstance(_v, list):
            _stack.extend(_v)

    def check_int_map(key, nonneg=False):
        v = manifest.get(key)
        if v is None:
            return
        if not isinstance(v, dict):
            fail(f"{key} must be a JSON object")
        for k, val in v.items():
            if not (is_nonneg(val) if nonneg else is_int(val)):
                fail(f"{key}.{k} must be an integer")

    check_int_map("warnings", nonneg=True)
    check_int_map("extra_counts")
    check_int_map("unmapped_tables", nonneg=True)

    we = manifest.get("warning_examples")
    if we is not None:
        if not isinstance(we, dict):
            fail("warning_examples must be a JSON object")
        for k, v in we.items():
            if not isinstance(v, list):
                fail(f"warning_examples.{k} must be a list")
            # Round-29 D29-P2-5 (`round29_declaration_values`):
            # exporter appends row ids (int) or example
            # strings; objects/arrays/bools are garbage.
            if not all(is_int(x) or isinstance(x, str)
                       for x in v):
                fail(f"warning_examples.{k} elements must be "
                     "integers or strings")

    rewrites = check_obj("rewrites", {
        "coupon_codes", "callback_nos", "trade_nos",
        "user_uuids", "user_tokens"})
    if rewrites is not None:
        for k, v in rewrites.items():
            if not isinstance(v, list):
                fail(f"rewrites.{k} must be a list")
            for entry in v:
                if not isinstance(entry, dict):
                    fail(f"rewrites.{k} entry must be an object")
                unknown = sorted(
                    set(entry) - {"id", "user_id", "old", "new"})
                if unknown:
                    fail(f"rewrites.{k} entry carries unknown "
                         f"field(s) {unknown}")
                if not (is_int(entry.get("id"))
                        or is_int(entry.get("user_id"))):
                    fail(f"rewrites.{k} entry must carry an "
                         "integer id/user_id")
                # Round-30 D30-P2-4 (`round30_declaration_layer2`):
                # a present id/user_id must itself be integer.
                for _f in ("id", "user_id"):
                    if _f in entry and not is_int(entry[_f]):
                        fail(f"rewrites.{k} entry {_f} must "
                             "be an integer")
                for f in ("old", "new"):
                    if not isinstance(entry.get(f), str):
                        fail(f"rewrites.{k} entry {f} must be "
                             "a string")

    for key in ("dropped_tables", "skipped_tables"):
        v = manifest.get(key)
        if v is None:
            continue
        if not isinstance(v, dict):
            fail(f"{key} must be a JSON object")
        for table, info in v.items():
            if not isinstance(info, dict):
                fail(f"{key}.{table} must be a JSON object")
            unknown = sorted(set(info) - {
                "rows", "min_created_at", "max_created_at",
                "reason"})
            if unknown:
                fail(f"{key}.{table} carries unknown "
                     f"field(s) {unknown}")
            if "rows" in info and not is_nonneg(info["rows"]):
                fail(f"{key}.{table}.rows must be a "
                     "non-negative integer")
            for f in ("min_created_at", "max_created_at"):
                if info.get(f) is not None and not is_int(info[f]):
                    fail(f"{key}.{table}.{f} must be an integer "
                         "or null")
            if info.get("reason") is not None and not isinstance(
                    info["reason"], str):
                fail(f"{key}.{table}.reason must be a string")

    dor = manifest.get("dropped_other_rows")
    if dor is not None:
        if not isinstance(dor, dict):
            fail("dropped_other_rows must be a JSON object")
        for kind, rows in dor.items():
            if not isinstance(rows, list):
                fail(f"dropped_other_rows.{kind} must be a list")
            for entry in rows:
                if not isinstance(entry, dict):
                    fail(f"dropped_other_rows.{kind} entry must "
                         "be an object")
                unknown = sorted(set(entry) - {
                    "id", "reason", "name", "tokenable_type"})
                if unknown:
                    fail(f"dropped_other_rows.{kind} entry "
                         f"carries unknown field(s) {unknown}")
                if "id" not in entry or not isinstance(
                        entry.get("reason"), str):
                    fail(f"dropped_other_rows.{kind} entry must "
                         "carry id and a string reason")
                if not (is_int(entry["id"])
                        or isinstance(entry["id"], str)):
                    fail(f"dropped_other_rows.{kind} entry id "
                         "must be an integer or string")
                for f in ("name", "tokenable_type"):
                    if entry.get(f) is not None and not \
                            isinstance(entry[f], str):
                        fail(f"dropped_other_rows.{kind} entry "
                             f"{f} must be a string")

    notes = manifest.get("schema_notes")
    if notes is not None:
        if not isinstance(notes, list) or not all(
                isinstance(x, str) for x in notes):
            fail("schema_notes must be a list of strings")

    source = check_obj("source", {
        "dump_file", "dump_sha256", "dump_bytes", "source_tz"})
    if source is not None:
        for f in ("dump_file", "dump_sha256", "source_tz"):
            if source.get(f) is not None and not isinstance(
                    source[f], str):
                fail(f"source.{f} must be a string")
        if source.get("dump_bytes") is not None and not is_nonneg(
                source["dump_bytes"]):
            fail("source.dump_bytes must be a non-negative "
                 "integer")
        sha = source.get("dump_sha256")
        if sha is not None and not (
                isinstance(sha, str) and len(sha) == 64
                and all(c in "0123456789abcdefABCDEF"
                        for c in sha)):
            fail("source.dump_sha256 must be 64 hex chars")

    retention = check_obj("retention", {
        "rule", "stat_months", "stat_users_days",
        "audit_log_months", "load_history_hours",
        "mail_log_days", "overrides_days",
        # Legacy/test spelling carried by older manifests.
        "stat_days", "audit_log_days", "load_history_days",
        # Step4 fixture form: kind -> rule string.
        "stat_users", "stat_servers", "admin_audit_logs",
        "mail_logs", "server_machine_load_history",
        "machine_load_history"})
    if retention is not None:
        if retention.get("rule") is not None and not isinstance(
                retention["rule"], str):
            fail("retention.rule must be a string")
        for f, v in retention.items():
            if f in ("rule", "overrides_days"):
                continue
            if f in ("stat_users", "stat_servers",
                     "admin_audit_logs", "mail_logs",
                     "server_machine_load_history",
                     "machine_load_history"):
                if v is not None and not isinstance(v, str):
                    fail(f"retention.{f} must be a string")
                continue
            if v is not None and not is_int(v):
                fail(f"retention.{f} must be an integer or null")
            if v is not None:
                cap = 1200 if f.endswith("_months") else (
                    876000 if f.endswith("_hours") else 36500)
                if not (0 <= v <= cap):
                    fail(f"retention.{f} out of range "
                         f"[0, {cap}]")
        overrides = retention.get("overrides_days")
        if overrides is not None:
            if not isinstance(overrides, dict):
                fail("retention.overrides_days must be an object")
            unknown = sorted(set(overrides) - {
                "stat_days", "audit_log_days",
                "load_history_days", "mail_log_days"})
            if unknown:
                fail("retention.overrides_days carries unknown "
                     f"field(s) {unknown}")
            for k, v in overrides.items():
                if not is_int(v) or not (0 <= v <= 36500):
                    fail(f"retention.overrides_days.{k} must be "
                         "an integer in [0, 36500]")

    rc = manifest.get("retention_cutoffs")
    if rc is not None:
        if not isinstance(rc, dict):
            fail("retention_cutoffs must be a JSON object")
        unknown = sorted(set(rc) - {
            "stat_users", "stat_servers", "admin_audit_logs",
            "machine_load_history", "mail_logs"})
        if unknown:
            fail("retention_cutoffs carries unknown kind(s) "
                 f"{unknown}")

    admin_override = check_obj("admin_override", {
        "user_id", "old_email", "new_email",
        "password_changed", "password_cost",
        "other_admin_emails"})
    if admin_override is not None:
        if admin_override.get("user_id") is not None and not is_int(
                admin_override["user_id"]):
            fail("admin_override.user_id must be an integer")
        for f in ("old_email", "new_email"):
            if admin_override.get(f) is not None and not isinstance(
                    admin_override[f], str):
                fail(f"admin_override.{f} must be a string")
        # Round-30 D30-P2-4 (`round30_declaration_layer2`):
        # new/other admin emails are emitted rows -> LDH.
        # old_email is the replaced original (may be IDN,
        # truthful declaration) and is exempt explicitly.
        _ne = admin_override.get("new_email")
        if isinstance(_ne, str) and not \
                _email_domain_ascii_ldh_round29(_ne):
            fail("admin_override.new_email domain must be "
                 "ASCII LDH (punycode)")
        if admin_override.get("password_changed") is not None \
                and not isinstance(
                    admin_override["password_changed"], bool):
            fail("admin_override.password_changed must be a "
                 "boolean")
        if admin_override.get("password_cost") is not None \
                and not is_nonneg(admin_override["password_cost"]):
            fail("admin_override.password_cost must be a "
                 "non-negative integer or null")
        others = admin_override.get("other_admin_emails")
        if others is not None and (
                not isinstance(others, list) or not all(
                    isinstance(x, str) for x in others)):
            fail("admin_override.other_admin_emails must be a "
                 "list of strings")
        if isinstance(others, list) and any(
                isinstance(x, str)
                and not _email_domain_ascii_ldh_round29(x)
                for x in others):
            fail("admin_override.other_admin_emails domains "
                 "must be ASCII LDH (punycode)")

    sentinel = check_obj("sentinel_plan", {"id", "name"})
    if sentinel is not None:
        if sentinel.get("id") is not None and not is_int(
                sentinel["id"]):
            fail("sentinel_plan.id must be an integer")
        if sentinel.get("name") is not None and not isinstance(
                sentinel["name"], str):
            fail("sentinel_plan.name must be a string")

    hidden = manifest.get("hidden_plans")
    if hidden is not None:
        if not isinstance(hidden, list):
            fail("hidden_plans must be a list")
        for entry in hidden:
            if not isinstance(entry, dict):
                fail("hidden_plans entry must be an object")
            unknown = sorted(set(entry) - {"id", "name", "reason"})
            if unknown:
                fail("hidden_plans entry carries unknown "
                     f"field(s) {unknown}")
            if not is_int(entry.get("id")):
                fail("hidden_plans entry has no integer id")
            for f in ("name", "reason"):
                if entry.get(f) is not None and not isinstance(
                        entry[f], str):
                    fail(f"hidden_plans entry {f} must be a "
                         "string")

    dropped = manifest.get("dropped")
    if dropped is not None:
        if not isinstance(dropped, list):
            fail("dropped must be a list")
        for entry in dropped:
            if not isinstance(entry, dict):
                fail("dropped entry must be an object")
            unknown = sorted(set(entry) - {
                "kind", "source_count", "reason",
                "target_expected_count"})
            if unknown:
                fail("dropped entry carries unknown "
                     f"field(s) {unknown}")
            if not isinstance(entry.get("kind"), str):
                fail("dropped entry has no string kind")
            for f in ("source_count", "target_expected_count"):
                if entry.get(f) is not None and not is_nonneg(
                        entry[f]):
                    fail(f"dropped entry {f} must be a "
                         "non-negative integer")
            if entry.get("reason") is not None and not isinstance(
                    entry["reason"], str):
                fail("dropped entry reason must be a string")

    for key in ("tool_version", "source_db", "exporter",
                "panel_tz"):
        if manifest.get(key) is not None and not isinstance(
                manifest[key], str):
            fail(f"{key} must be a string")

    resumed = manifest.get("resumed_from")
    if resumed is not None:
        if not isinstance(resumed, dict):
            fail("resumed_from must be a JSON object or null")
        unknown = sorted(set(resumed) - {
            "exported_at", "previous_kinds",
            "dump_sha256_changed"})
        if unknown:
            fail("resumed_from carries unknown "
                 f"field(s) {unknown}")
        if resumed.get("exported_at") is not None and \
                _parse_exported_at_round28(
                    resumed["exported_at"]) is None:
            fail("resumed_from.exported_at must use the "
                 "exported_at grammar (epoch or RFC3339)")
        if resumed.get("dump_sha256_changed") is not None \
                and not isinstance(
                    resumed["dump_sha256_changed"], bool):
            fail("resumed_from.dump_sha256_changed must be a "
                 "boolean")
        previous = resumed.get("previous_kinds")
        if previous is not None:
            if not isinstance(previous, dict):
                fail("resumed_from.previous_kinds must be an "
                     "object")
            for kind, entry in previous.items():
                # Same declaration shape as kinds.<kind>.
                _normalize_kind_meta(kind, entry)
    previous_top = manifest.get("previous_kinds")
    if previous_top is not None:
        if not isinstance(previous_top, dict):
            fail("previous_kinds must be a JSON object")
        for kind, entry in previous_top.items():
            _normalize_kind_meta(kind, entry)
    resume_q = manifest.get(
        "_resume_quarantine_subscribe_dropped")
    if resume_q is not None:
        if not isinstance(resume_q, dict) or any(
                not is_nonneg(v) for v in resume_q.values()):
            fail("_resume_quarantine_subscribe_dropped must "
                 "be an object of non-negative integers")


def normalize_manifest(manifest):
    """Return (normalized_manifest, shape). The normalized manifest has
    the same top-level keys, with `kinds`, `quarantine` and `orphans`
    replaced by their internal forms (see above) and `shape` recorded."""
    if not isinstance(manifest, dict):
        raise BundleError("manifest must be a JSON object")
    if manifest.get("kinds") is not None and not isinstance(
            manifest.get("kinds"), dict):
        raise BundleError("manifest kinds must be a JSON object")
    if manifest.get("files") is not None and not isinstance(
            manifest.get("files"), list):
        raise BundleError("manifest files must be a list")
    # Round-27 D27-P2-1 (`round27_verify_importer_parity9`):
    # manifest top-level / files[] unknown keys declared
    # data both sides silently dropped. Known set = exporter
    # manifest + Step4/fixture spellings verify consumes.
    _known_top = {
        "bundle_format_version", "tool", "tool_version",
        "exported_at", "source", "retention",
        "retention_cutoffs", "bundle_json_sha256", "kinds",
        "files", "quarantine", "warnings",
        "warning_examples", "extra_counts", "rewrites",
        "orphans", "dropped_other_rows", "admin_override",
        "dropped_tables", "skipped_tables",
        "unmapped_tables", "schema_notes", "resumed_from",
        "orphan_plan_orders", "sentinel_plan",
        "hidden_plans", "dropped", "source_db", "exporter",
        "panel_tz", "_resume_quarantine_subscribe_dropped",
        "previous_kinds",
    }
    _unknown_top = sorted(set(manifest) - _known_top)
    if _unknown_top:
        raise BundleError(
            f"manifest carries unknown top-level field(s) "
            f"{_unknown_top}; declared data there would be "
            "silently dropped")
    if isinstance(manifest.get("files"), list):
        for _entry in manifest["files"]:
            if isinstance(_entry, dict):
                _unknown_f = sorted(set(_entry) - {
                    "kind", "path", "rows", "sha256",
                    "min_id", "max_id"})
                if _unknown_f:
                    raise BundleError(
                        "manifest files[] entry carries "
                        f"unknown field(s) {_unknown_f}; "
                        "declared data there would be "
                        "silently dropped")
    _check_manifest_subobjects_round28(manifest)
    shape = _manifest_shape(manifest)
    norm = dict(manifest)
    kinds_meta = manifest.get("kinds", {}) or {}
    norm["kinds"] = {k: _normalize_kind_meta(k, m)
                     for k, m in kinds_meta.items()}
    norm["quarantine"] = _normalize_quarantine(manifest.get("quarantine"))
    norm["orphans"] = _normalize_orphans(manifest)
    norm["shape"] = shape
    return norm, shape


# ---------------------------------------------------------------------------
# Bundle loading
# ---------------------------------------------------------------------------

class BundleError(Exception):
    pass


MAX_MANIFEST_BYTES = 64 * 1024 * 1024
MAX_BUNDLE_JSON_BYTES = 256 * 1024 * 1024
MAX_JSONL_LINE_BYTES = 16 * 1024 * 1024

# Kinds shipped as chunked JSONL (mirror of the exporter's JSONL_KINDS
# minus the subscribe kinds the importer rejects). Rows for these
# kinds inside bundle.json would double-import (D-M25/D-M44).
V2_JSONL_KINDS = frozenset({
    "users", "orders", "commission_logs", "gift_card_codes",
    "gift_card_usages", "tickets", "ticket_messages", "mail_logs",
    "stats", "stat_users", "stat_servers", "traffic_reset_logs",
    "machine_load_history", "admin_audit_logs", "access_tokens",
})

# Round-24 D24-P2-1 (`round24_verify_cross_file`): kind sets
# aligned with the importer (ops_cli V2_BUNDLE_JSON_KINDS /
# V2_JSONL_KINDS + quarantine/plugins). subscribe_logs/abuse
# are exporter drop-kinds: an empty declaration is the real
# exporter shape, but any chunk/count declaration is data the
# importer aborts on. plugins is importer-accepted and dropped.
BUNDLE_JSON_KINDS_ROUND24 = frozenset({
    "settings", "server_groups", "server_routes", "server_machines",
    "plans", "servers", "payments", "coupons", "gift_card_templates",
    "invite_codes", "notices", "knowledge", "mail_templates",
    "subscribe_templates",
})
SUBSCRIBE_DROP_KINDS_ROUND24 = frozenset(
    {"subscribe_logs", "subscribe_abuse"})



# Round-25 D25-P2-1 (`round25_verify_importer_parity`):
# seventh false-green layer. Verify and the importer are
# aligned shape by shape; where they differed, verify now
# REJECTS what the importer aborts on or silently drops
# (never the reverse), so verify-green implies the import
# reads the same rows verify checked.
_RUST_TRIM_ROUND25 = (
    "\t\n\x0b\x0c\r \x85\xa0\u1680"
    "\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007"
    "\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000")


def _rust_trim_round25(text):
    # Rust str::trim (Unicode White_Space), NOT Python
    # str.strip (which also strips \x1c-\x1f, \x85 handled
    # the same, and other importer-visible characters).
    return text.strip(_RUST_TRIM_ROUND25)


def _jsonl_lines_round25(text):
    # The importer splits chunk files on b'\n' only
    # (read_until); Python universal-newline iteration also
    # split on \r / \r\n / \x85, so a CR-only chunk
    # verified as N rows and aborted the import as one
    # unparseable line.
    return text.split("\n")


# Importer row schema mirror (ops_cli Legacy*Record): every
# known field's serde type, checked when present; fields
# without #[serde(default)] are required keys (Option<T>
# without default = key required, null allowed). Unknown
# fields pass (serde ignores them). Classes: i64/i32/i16
# int range, str, bool, f64, value (any), prices
# (map str->i64), de_bool (any: importer coerces).
# "?" prefix = Option (null allowed).
_ROW_SCHEMA_ROUND25 = {
    "server_groups": ({"id": "i64", "name": "str",
                       "created_at": "?i64", "updated_at": "?i64"},
                      {"id", "name", "created_at", "updated_at"}),
    "plans": ({"id": "i64", "group_id": "i64",
               "transfer_enable": "i64", "name": "str",
               "speed_limit": "?i32", "device_limit": "?i32",
               "show": "bool", "sell": "bool", "renew": "bool",
               "content": "?str", "sort": "?i32", "tags": "value",
               "reset_traffic_method": "?i16",
               "capacity_limit": "?i32",
               "month_price": "?i64", "quarter_price": "?i64",
               "half_year_price": "?i64", "year_price": "?i64",
               "two_year_price": "?i64",
               "three_year_price": "?i64",
               "onetime_price": "?i64", "reset_price": "?i64",
               "prices": "prices", "created_at": "?i64",
               "updated_at": "?i64"},
              {"id", "group_id", "transfer_enable", "name",
               "speed_limit", "device_limit", "content",
               "month_price", "quarter_price",
               "half_year_price", "year_price",
               "two_year_price", "three_year_price",
               "onetime_price", "reset_price"}),
    "servers": ({"id": "i64", "type": "str", "code": "?str",
                 "parent_id": "?i64", "machine_id": "?i64",
                 "group_ids": "value", "route_ids": "value",
                 "name": "str", "rate": "?str",
                 "rate_bps": "?i64", "rate_time_enable": "?bool",
                 "rate_time_ranges": "value",
                 "transfer_enable": "?i64", "u": "?i64",
                 "d": "?i64", "host": "str", "port": "value",
                 "server_port": "i32", "tags": "value",
                 "excludes": "value", "ips": "value",
                 "protocol_settings": "value",
                 "custom_outbounds": "value",
                 "custom_routes": "value",
                 "cert_config": "value", "show": "bool",
                 "enabled": "?bool", "sort": "?i32",
                 "created_at": "?i64", "updated_at": "?i64"},
                {"id", "type", "parent_id", "name", "rate",
                 "rate_bps", "host", "port", "server_port",
                 "sort", "created_at"}),
    "users": ({"id": "?i64", "invite_user_id": "?i64",
               "parent_id": "?i64", "telegram_id": "?i64",
               "email": "str", "password": "str",
               "password_algo": "?str", "password_salt": "?str",
               "balance": "i64", "discount": "?i32",
               "commission_type": "?i16",
               "commission_rate": "?i32",
               "commission_auto_check": "?bool",
               "commission_balance": "i64", "t": "?i64",
               "u": "i64", "d": "i64",
               "transfer_enable": "i64", "banned": "bool",
               "is_admin": "bool", "is_staff": "bool",
               "last_login_at": "?i64",
               "last_login_ip": "?value", "uuid": "?str",
               "token": "?str", "group_id": "?i64",
               "plan_id": "?i64", "speed_limit": "?i32",
               "device_limit": "?i32", "online_count": "?i32",
               "last_online_at": "?i64",
               "remind_expire": "?bool",
               "remind_traffic": "?bool",
               "expired_at": "?i64", "next_reset_at": "?i64",
               "last_reset_at": "?i64", "reset_count": "?i32",
               "remarks": "?str", "created_at": "?i64",
               "updated_at": "?i64"},
              {"email", "password", "password_algo",
               "password_salt", "uuid", "token", "group_id",
               "plan_id", "expired_at", "created_at"}),
    "server_routes": ({"id": "i64", "remarks": "str",
                       "match": "value", "action": "str",
                       "action_value": "?str",
                       "created_at": "?i64",
                       "updated_at": "?i64"},
                      {"id", "remarks", "action"}),
    "server_machines": ({"id": "i64", "name": "str",
                         "token": "str", "notes": "?str",
                         "is_active": "?bool",
                         "last_seen_at": "?i64",
                         "load_status": "value",
                         "created_at": "?i64",
                         "updated_at": "?i64"},
                        {"id", "name", "token"}),
    "machine_load_history": ({"id": "i64", "machine_id": "i64",
                              "cpu": "?f64", "cpu_bps": "?i32",
                              "mem_total": "?i64",
                              "mem_used": "?i64",
                              "disk_total": "?i64",
                              "disk_used": "?i64",
                              "net_in_speed": "?f64",
                              "net_out_speed": "?f64",
                              "recorded_at": "?i64",
                              "created_at": "?i64",
                              "updated_at": "?i64"},
                             {"id", "machine_id"}),
    "payments": ({"id": "i64", "uuid": "?str",
                  "payment": "str", "name": "str",
                  "icon": "?str", "config": "value",
                  "notify_domain": "?str",
                  "handling_fee_fixed": "?i64",
                  "handling_fee_percent": "?f64",
                  "handling_fee_percent_bps": "?i32",
                  "enable": "?bool", "sort": "?i32",
                  "created_at": "?i64", "updated_at": "?i64"},
                 {"id", "payment", "name"}),
    "coupons": ({"id": "i64", "code": "str", "name": "str",
                 "type": "i16", "value": "i64",
                 "show": "?bool", "limit_use": "?i32",
                 "limit_use_with_user": "?i32",
                 "limit_plan_ids": "value",
                 "limit_period": "value",
                 "started_at": "?i64", "ended_at": "?i64",
                 "created_at": "?i64", "updated_at": "?i64"},
                {"id", "code", "name", "type", "value"}),
    "orders": ({"id": "i64", "invite_user_id": "?i64",
                "user_id": "i64", "plan_id": "i64",
                "coupon_id": "?i64", "payment_id": "?i64",
                "type": "i16", "period": "str",
                "trade_no": "str", "callback_no": "?str",
                "total_amount": "?i64",
                "handling_amount": "?i64",
                "discount_amount": "?i64",
                "surplus_amount": "?i64",
                "surplus_credit": "?i64",
                "refund_amount": "?i64",
                "balance_amount": "?i64",
                "surplus_order_ids": "value",
                "status": "?i16",
                "commission_status": "?i16",
                "commission_balance": "?i64",
                "actual_commission_balance": "?i64",
                "paid_at": "?i64", "created_at": "?i64",
                "updated_at": "?i64"},
               {"id", "user_id", "plan_id", "type", "period",
                "trade_no"}),
    "invite_codes": ({"id": "i64", "user_id": "i64",
                      "code": "str", "status": "de_bool",
                      "pv": "?i32", "created_at": "?i64",
                      "updated_at": "?i64"},
                     {"id", "user_id", "code"}),
    "commission_logs": ({"id": "i64", "invite_user_id": "i64",
                         "user_id": "i64", "trade_no": "str",
                         "order_amount": "?i64",
                         "get_amount": "?i64",
                         "created_at": "?i64",
                         "updated_at": "?i64"},
                        {"id", "invite_user_id", "user_id",
                         "trade_no"}),
    "gift_card_templates": ({"id": "i64", "name": "str",
                             "description": "?str",
                             "type": "i16", "status": "de_bool",
                             "conditions": "value",
                             "rewards": "value",
                             "limits": "value",
                             "special_config": "value",
                             "icon": "?str",
                             "background_image": "?str",
                             "theme_color": "?str",
                             "sort": "?i32", "admin_id": "i64",
                             "created_at": "?i64",
                             "updated_at": "?i64"},
                            {"id", "name", "type", "admin_id"}),
    "gift_card_codes": ({"id": "i64", "template_id": "i64",
                         "code": "str", "batch_id": "?str",
                         "status": "?i16", "user_id": "?i64",
                         "used_at": "?i64",
                         "expires_at": "?i64",
                         "actual_rewards": "value",
                         "usage_count": "?i32",
                         "max_usage": "?i32",
                         "metadata": "value",
                         "created_at": "?i64",
                         "updated_at": "?i64"},
                        {"id", "template_id", "code"}),
    "gift_card_usages": ({"id": "i64", "code_id": "i64",
                          "template_id": "i64",
                          "user_id": "i64",
                          "invite_user_id": "?i64",
                          "rewards_given": "value",
                          "invite_rewards": "value",
                          "user_level_at_use": "?i32",
                          "plan_id_at_use": "?i64",
                          "multiplier_applied": "?f64",
                          "multiplier_bps": "?i32",
                          "ip_address": "?str",
                          "user_agent": "?str",
                          "notes": "?str",
                          "created_at": "?i64"},
                         {"id", "code_id", "template_id",
                          "user_id"}),
    "tickets": ({"id": "i64", "user_id": "i64",
                 "subject": "str", "level": "?i16",
                 "status": "?i16", "reply_status": "?i16",
                 "last_reply_user_id": "?i64",
                 "created_at": "?i64", "updated_at": "?i64"},
                {"id", "user_id", "subject"}),
    "ticket_messages": ({"id": "i64", "user_id": "i64",
                         "ticket_id": "i64", "message": "str",
                         "created_at": "?i64",
                         "updated_at": "?i64"},
                        {"id", "user_id", "ticket_id",
                         "message"}),
    "notices": ({"id": "i64", "sort": "?i32",
                 "title": "str", "content": "str",
                 "show": "?bool", "img_url": "?str",
                 "tags": "value", "created_at": "?i64",
                 "updated_at": "?i64"},
                {"id", "title", "content"}),
    "knowledge": ({"id": "i64", "language": "str",
                   "category": "str", "title": "str",
                   "body": "str", "sort": "?i32",
                   "show": "?bool", "created_at": "?i64",
                   "updated_at": "?i64"},
                  {"id", "language", "category", "title",
                   "body"}),
    "mail_templates": ({"id": "i64", "name": "str",
                        "subject": "str", "content": "str",
                        "created_at": "?i64",
                        "updated_at": "?i64"},
                       {"id", "name", "subject", "content"}),
    "subscribe_templates": ({"id": "i64", "name": "str",
                             "content": "?str",
                             "created_at": "?i64",
                             "updated_at": "?i64"},
                            {"id", "name"}),
    "mail_logs": ({"id": "i64", "email": "str",
                   "subject": "str", "template_name": "str",
                   "error": "?str", "created_at": "?i64",
                   "updated_at": "?i64"},
                  {"id", "email", "subject", "template_name"}),
    "stats": ({"id": "i64", "record_at": "?i64",
               "record_type": "?str", "order_count": "?i32",
               "order_total": "?i64",
               "commission_count": "?i32",
               "commission_total": "?i64",
               "paid_count": "?i32", "paid_total": "?i64",
               "register_count": "?i32",
               "invite_count": "?i32",
               "transfer_used_total": "value",
               "created_at": "?i64", "updated_at": "?i64"},
              {"id"}),
    "stat_users": ({"id": "i64", "user_id": "i64",
                    "server_rate": "?f64",
                    "server_rate_bps": "?i64", "u": "?i64",
                    "d": "?i64", "record_type": "?str",
                    "record_at": "?i64",
                    "created_at": "?i64",
                    "updated_at": "?i64"},
                   {"id", "user_id"}),
    "stat_servers": ({"id": "i64", "server_id": "i64",
                      "server_type": "str", "u": "?i64",
                      "d": "?i64", "record_type": "?str",
                      "record_at": "?i64",
                      "created_at": "?i64",
                      "updated_at": "?i64"},
                     {"id", "server_id", "server_type"}),
    "traffic_reset_logs": ({"id": "i64", "user_id": "i64",
                            "reset_type": "str",
                            "reset_time": "?i64",
                            "old_upload": "?i64",
                            "old_download": "?i64",
                            "old_total": "?i64",
                            "new_upload": "?i64",
                            "new_download": "?i64",
                            "new_total": "?i64",
                            "trigger_source": "str",
                            "metadata": "value",
                            "created_at": "?i64",
                            "updated_at": "?i64"},
                           {"id", "user_id", "reset_type",
                            "trigger_source"}),
    "admin_audit_logs": ({"id": "i64", "admin_id": "i64",
                          "action": "str", "method": "str",
                          "uri": "str", "request_data": "value",
                          "ip": "?str", "created_at": "?i64",
                          "updated_at": "?i64"},
                         {"id", "admin_id", "action",
                          "method", "uri"}),
    "access_tokens": ({"id": "i64",
                       "tokenable_type": "?str",
                       "tokenable_id": "i64", "name": "str",
                       "token": "str", "abilities": "value",
                       "last_used_at": "?i64",
                       "expires_at": "?i64",
                       "created_at": "?i64",
                       "updated_at": "?i64"},
                      {"id", "tokenable_id", "name", "token"}),
}
_INT_RANGES_ROUND25 = {"i64": (-(2 ** 63), 2 ** 63 - 1),
                       "i32": (-(2 ** 31), 2 ** 31 - 1),
                       "i16": (-(2 ** 15), 2 ** 15 - 1)}


def _check_field_round25(kind, field, cls, value, where):
    optional = cls.startswith("?")
    base = cls[1:] if optional else cls
    if value is None:
        if optional or base == "value":
            return
        raise BundleError(
            f"{where}: {kind}.{field} must not be null "
            "(importer serde type is not Option)")
    if base in _INT_RANGES_ROUND25:
        lo, hi = _INT_RANGES_ROUND25[base]
        if isinstance(value, bool) or not isinstance(value, int) \
                or not lo <= value <= hi:
            raise BundleError(
                f"{where}: {kind}.{field} must be a {base} "
                f"integer, got {value!r}")
    elif base == "str":
        if not isinstance(value, str):
            raise BundleError(
                f"{where}: {kind}.{field} must be a string, "
                f"got {type(value).__name__}")
    elif base == "bool":
        if not isinstance(value, bool):
            raise BundleError(
                f"{where}: {kind}.{field} must be a boolean, "
                f"got {value!r}")
    elif base == "f64":
        if isinstance(value, bool) or not isinstance(
                value, (int, float)) or (
                isinstance(value, float)
                and not math.isfinite(value)):
            raise BundleError(
                f"{where}: {kind}.{field} must be a finite "
                f"number, got {value!r}")
    elif base == "prices":
        if not isinstance(value, dict) or any(
                isinstance(v, bool) or not isinstance(v, int)
                or not -(2 ** 63) <= v <= 2 ** 63 - 1
                for v in value.values()):
            raise BundleError(
                f"{where}: {kind}.prices must be an object "
                "of integer cents (importer "
                "BTreeMap<String, i64>)")
    # value / de_bool: any JSON value is importer-accepted.


def _check_row_schema_round25(kind, row, where):
    schema = _ROW_SCHEMA_ROUND25.get(kind)
    if schema is None or not isinstance(row, dict):
        return
    fields, required = schema
    for field in sorted(required):
        if field not in row:
            raise BundleError(
                f"{where}: {kind} row is missing required "
                f"field {field!r} (importer serde aborts)")
    for field, cls in fields.items():
        if field in row:
            _check_field_round25(kind, field, cls,
                                 row[field], where)


def _check_settings_meta_round25(small, where):
    meta = small.get("settings_meta")
    if meta is None:
        return
    if not isinstance(meta, dict):
        raise BundleError(
            f"{where}: settings_meta must be a JSON object")
    # Round-28 D28-P2-6 (`round28_manifest_subobjects`):
    # unknown meta keys and normalized-name collisions
    # reject -- verify took the first colliding entry,
    # the importer BTreeMap took the last.
    _seen_norm = {}
    for name, entry in meta.items():
        if not isinstance(entry, dict):
            raise BundleError(
                f"{where}: settings_meta[{name!r}] must be "
                "a JSON object (importer LegacySettingMeta)")
        _unknown_meta = sorted(set(entry) - {"group", "type"})
        if _unknown_meta:
            raise BundleError(
                f"{where}: settings_meta[{name!r}] carries "
                f"unknown field(s) {_unknown_meta}")
        _norm_name = _ascii_lower(_rust_trim(str(name)))
        if _norm_name in _seen_norm and \
                _seen_norm[_norm_name] != name:
            raise BundleError(
                f"{where}: settings_meta names "
                f"{_seen_norm[_norm_name]!r} and {name!r} "
                "collide after normalization")
        _seen_norm[_norm_name] = name
        for field in ("group", "type"):
            value = entry.get(field)
            if value is not None and not isinstance(value, str):
                raise BundleError(
                    f"{where}: settings_meta[{name!r}].{field} "
                    "must be a string or null")



# Round-30 D30-P2-3 (`round30_anchor_range`): anchor must
# be chrono-representable; the extended offset range let
# the importer silently re-anchor at import time.
_EXPORTED_AT_MIN_ROUND28 = -62167219200
_EXPORTED_AT_MAX_ROUND28 = 253402300799


def _parse_exported_at_round28(value):
    """Round-28 D28-P2-7 (`round28_exported_at_chrono`):
    one chrono RFC3339 grammar + epoch derivation shared
    by load validation and retention anchoring. Accepts
    year 0000, leap second 60, lowercase t/z and space
    separator; integer and string spellings of the same
    instant share one range."""
    if _is_int_round22(value):
        if _EXPORTED_AT_MIN_ROUND28 <= value <= \
                _EXPORTED_AT_MAX_ROUND28:
            return int(value)
        return None
    if not isinstance(value, str):
        return None
    m = re.fullmatch(
        r"(\d{4})-(\d{2})-(\d{2})[Tt ]"
        r"(\d{2}):(\d{2}):(\d{2})"
        r"(?:\.(\d+))?"
        r"([Zz]|[+-]\d{2}:\d{2})", value)
    if not m:
        return None
    year, month, day, hour, minute, second = (
        int(m.group(i)) for i in range(1, 7))
    if not (1 <= month <= 12 and hour <= 23
            and minute <= 59 and second <= 60):
        return None
    leap = year % 4 == 0 and (
        year % 100 != 0 or year % 400 == 0)
    days_in_month = (
        31, 29 if leap else 28, 31, 30, 31, 30,
        31, 31, 30, 31, 30, 31)[month - 1]
    if not (1 <= day <= days_in_month):
        return None
    offset = m.group(8)
    offset_seconds = 0
    if offset not in ("Z", "z"):
        oh, om = int(offset[1:3]), int(offset[4:6])
        if oh > 23 or om > 59:
            return None
        offset_seconds = oh * 3600 + om * 60
        if offset[0] == "-":
            offset_seconds = -offset_seconds
    # Days-from-civil (proleptic Gregorian, year 0 legal).
    y = year - (1 if month <= 2 else 0)
    era = (y if y >= 0 else y - 399) // 400
    yoe = y - era * 400
    mp = (month + 9) % 12
    doy = (153 * mp + 2) // 5 + day - 1
    doe = yoe * 365 + yoe // 4 - yoe // 100 + doy
    days = era * 146097 + doe - 719468
    # Round-29 D29-P2-6 (`round29_leap_second_epoch`):
    # chrono maps :60 to second 59 + 1e9 ns, so
    # timestamp() is the 59-second epoch, NOT +1 carry.
    epoch = (days * 86400 + hour * 3600 + minute * 60
             + min(second, 59) - offset_seconds)
    if not (_EXPORTED_AT_MIN_ROUND28 <= epoch
            <= _EXPORTED_AT_MAX_ROUND28):
        return None
    return epoch


def _check_manifest_serde_round25(manifest):
    """Importer-serde strictness for manifest fields the
    normalizer used to coerce or ignore (shape class 3)."""
    version = manifest.get("bundle_format_version")
    if not _is_int_round22(version) or version != 2:
        raise BundleError(
            "manifest bundle_format_version must be 2, got "
            f"{version!r} (importer aborts on any other "
            "version, including a missing one)")
    tool = manifest.get("tool")
    if tool is not None and not isinstance(tool, str):
        raise BundleError("manifest tool must be a string")
    bsha = manifest.get("bundle_json_sha256")
    if bsha is not None and not isinstance(bsha, str):
        raise BundleError(
            "manifest bundle_json_sha256 must be a string")
    for key in ("orphan_plan_orders",):
        if manifest.get(key) is not None and not isinstance(
                manifest[key], list):
            raise BundleError(f"manifest {key} must be a list")
    kinds_meta = manifest.get("kinds") or {}
    if isinstance(kinds_meta, dict):
        for kind, meta in kinds_meta.items():
            if not isinstance(meta, dict):
                raise BundleError(
                    f"manifest kinds.{kind} must be a JSON "
                    "object")
            for field in ("exported", "count",
                          "rows_in_bundle_json"):
                value = meta.get(field)
                if value is not None and not \
                        _is_nonneg_int_round22(value):
                    raise BundleError(
                        f"manifest kinds.{kind}.{field} must "
                        "be a non-negative integer")
            for field in ("min_id", "max_id"):
                value = meta.get(field)
                if value is not None and not (
                        _is_int_round22(value)
                        and -(2 ** 63) <= value < 2 ** 63):
                    raise BundleError(
                        f"manifest kinds.{kind}.{field} must "
                        "be an i64 integer (importer "
                        "Option<i64> serde)")
            for field in ("file", "sha256"):
                value = meta.get(field)
                if value is not None and not isinstance(
                        value, str):
                    raise BundleError(
                        f"manifest kinds.{kind}.{field} must "
                        "be a string")
    # Round-26 D26-P2-6 / Round-28 D28-P2-7
    # (`round28_exported_at_chrono`): one accepted set =
    # chrono parse_from_rfc3339 (year 0000, leap second,
    # lowercase t/z, space separator) or integer epoch in
    # the same range; validation and derivation share
    # _parse_exported_at_round28.
    _ea = manifest.get("exported_at")
    if _ea is not None and _parse_exported_at_round28(_ea) is None:
        raise BundleError(
            "manifest exported_at must be RFC3339 with "
            "offset or an integer epoch in the same range; "
            f"got {_ea!r} (the importer would silently "
            "re-anchor retention at import time)")
    quarantine = manifest.get("quarantine")
    if quarantine is not None:
        if not isinstance(quarantine, dict):
            raise BundleError(
                "manifest quarantine must be a JSON object")
        for field in ("file", "sha256"):
            value = quarantine.get(field)
            if value is not None and not isinstance(value, str):
                raise BundleError(
                    f"manifest quarantine.{field} must be a "
                    "string")
        count = quarantine.get("count")
        if count is not None and not _is_nonneg_int_round22(
                count):
            raise BundleError(
                "manifest quarantine.count must be a "
                "non-negative integer")
        reasons = quarantine.get("reasons")
        if reasons is not None:
            if not isinstance(reasons, dict) or any(
                    not _is_nonneg_int_round22(v)
                    for v in reasons.values()):
                raise BundleError(
                    "manifest quarantine.reasons must be an "
                    "object of non-negative integer counts "
                    "(importer BTreeMap<String, usize>)")


def _read_json_capped(path: Path, cap: int, what: str,
                      dup_mode_round28=None):
    if path.is_symlink():
        raise BundleError(f"{what} is a symlink: {path.name}")
    size = path.stat().st_size
    if size > cap:
        raise BundleError(f"{what} is {size} bytes (cap {cap})")
    try:
        # Round-19 D19-P2-1 (`round19_top_level_serde_loads`):
        # manifest/small-file loads reject NaN/Infinity/1e999
        # exactly like the importer's serde parse.
        return _loads_serde_round18(
            path.read_text(encoding="utf-8"),
            dup_mode_round28=dup_mode_round28)
    except (ValueError, OSError) as exc:
        raise BundleError(f"cannot parse {what}: {exc}")


def _settings_rows(small: dict):
    settings = small.get("settings", {})
    if not isinstance(settings, dict):
        raise BundleError("bundle.json settings must be an object")
    meta = small.get("settings_meta") or {}
    if not isinstance(meta, dict):
        meta = {}
    # Round-9 D9-P2-1: mirror importer name normalization
    # (trim + ascii-lower, skip empty, dedupe exact-lowercase wins,
    # meta looked up by normalized name).
    def _norm(n):
        # D15-P2-3: Rust trim + ascii-lower exactly.
        return _ascii_lower(_rust_trim(str(n)))
    items = sorted(settings.items(),
                   key=lambda kv: (_norm(kv[0]),
                                   _rust_trim(str(kv[0])) != _norm(kv[0]),
                                   str(kv[0])))
    meta_norm = {}
    for mk, mv in meta.items():
        meta_norm.setdefault(_norm(mk), mv)
    rows = []
    seen = set()
    for name, value in items:
        norm = _norm(name)
        if not norm or norm in seen:
            continue
        seen.add(norm)
        if _is_protected_setting(norm):
            continue  # importer skips protected keys (D7-P2-4)
        entry = meta_norm.get(norm) or {}
        rows.append({
            "name": norm,
            "value": encode_setting_value(value),
            "group": entry.get("group") if isinstance(entry, dict) else None,
            "type": entry.get("type") if isinstance(entry, dict) else None,
        })
    return rows


def _decimal_to_bps_round26(value):
    # Importer decimal_to_bps: round half away from zero
    # (Rust f64::round), clamp, non-finite -> 0.
    import math
    if not math.isfinite(value):
        return 0
    x = max(-9.0e18, min(9.0e18, value * 10000.0))
    r = math.floor(x + 0.5) if x >= 0 else math.ceil(x - 0.5)
    return max(-9_000_000_000_000_000_000,
               min(9_000_000_000_000_000_000, int(r)))


def _percent_to_bps_round26(value):
    import math
    if not math.isfinite(value):
        return 0
    x = max(0.0, min(10000.0, value * 100.0))
    r = math.floor(x + 0.5) if x >= 0 else math.ceil(x - 0.5)
    return max(0, min(10000, int(r)))



# Round-27 D27-P2-3..7 (`round27_verify_importer_parity9`):
# ninth verify/importer parity layer. Loaded rows mirror the
# importer's stored form (truncation / clamp / defaults /
# credential + email normalization / coupon+callback probe
# rewrite / timestamp range); shapes the importer aborts on
# (owner-map duplicates, enums, bundle-internal FK breaks)
# reject at load. FK rule is bundle-self-contained only when
# the parent kind is present in the bundle: a target-resident
# parent can still satisfy the importer, so an absent parent
# kind never rejects here (stated in fix-round27.md).
_TRUNC_ROUND27 = {
    "payments": {"name": 255, "notify_domain": 255},
    "coupons": {"code": 64, "name": 255},
    "invite_codes": {"code": 32},
    "orders": {"trade_no": 36, "callback_no": 255},
    "commission_logs": {"trade_no": 36},
    "gift_card_templates": {"name": 255, "icon": 255,
                            "background_image": 255,
                            "theme_color": 16},
    "gift_card_codes": {"code": 32, "batch_id": 32},
    "gift_card_usages": {"ip_address": 128},
    "tickets": {"subject": 255},
    "notices": {"title": 255, "img_url": 512},
    "knowledge": {"language": 16, "category": 255,
                  "title": 255},
    "mail_templates": {"name": 64, "subject": 255},
    "subscribe_templates": {"name": 64},
    "mail_logs": {"email": 64, "subject": 255,
                  "template_name": 64},
    "stat_servers": {"server_type": 32},
    "traffic_reset_logs": {"reset_type": 50,
                           "trigger_source": 50},
    "admin_audit_logs": {"action": 64, "method": 10,
                         "uri": 512, "ip": 128},
    "access_tokens": {"name": 255},
}
_NONNEG_ROUND27 = {
    "gift_card_codes": {"usage_count": 0, "max_usage": 1},
    "tickets": {"level": 0},
    "stats": {"order_count": 0, "order_total": 0,
              "commission_count": 0, "commission_total": 0,
              "paid_count": 0, "paid_total": 0,
              "register_count": 0, "invite_count": 0,
              "transfer_used_total": 0},
    "stat_users": {"u": 0, "d": 0},
    "stat_servers": {"u": 0, "d": 0},
    "machine_load_history": {"mem_total": 0, "mem_used": 0,
                             "disk_total": 0,
                             "disk_used": 0},
}


def _domain_to_ascii_round28(domain):
    """Round-28 D28-P2-1 (`round28_idna_uts46`): stdlib
    UTS-46 non-transitional domain mapping, mirroring
    url::Host::parse. Python's idna codec is IDNA-2003
    transitional (fass for faß, sigma folding, ZWJ/SHY
    stripping) and split verify from the importer.
    Returns ASCII domain or None (caller falls back to
    Unicode-lower, the importer's reject form).
    Bidi/CONTEXT rules are not fully implemented; the
    deviation/punycode core is exact."""
    if not domain:
        return None
    # url rejects spaces/controls and the joiner/soft-
    # hyphen shapes IDNA-2003 silently stripped.
    for ch in domain:
        o = ord(ch)
        if ch.isspace() or o < 0x20 or o == 0x7f or \
                ch in "\u00ad\u200c\u200d":
            return None
    # Ideographic/fullwidth label separators map to dot.
    domain = domain.translate({
        0x3002: ".", 0xff0e: ".", 0xff61: "."})
    mapped = []
    for ch in domain:
        if ch == "\u1e9e":  # capital sharp S -> ß (non-transitional)
            mapped.append("\u00df")
        elif ch == "\u03a3":  # Sigma -> σ, never final ς
            mapped.append("\u03c3")
        else:
            mapped.append(
                unicodedata.normalize("NFKC", ch).lower())
    text = unicodedata.normalize("NFC", "".join(mapped))
    # NFKC must not smuggle ASCII punctuation (℀ -> a/c,
    # ＠ -> @): url rejects those domains outright.
    for ch in text:
        if ord(ch) < 0x80 and not (
                ch.isalnum() or ch in "-._"):
            return None
    labels = text.split(".")
    out_labels = []
    for idx, label in enumerate(labels):
        if label == "":
            # Only a trailing root dot may be empty.
            if idx == len(labels) - 1 and len(labels) > 1:
                out_labels.append("")
                continue
            return None
        if all(ord(c) < 0x80 for c in label):
            out_labels.append(label)
            continue
        for ch in label:
            if ch in "-_":
                continue
            if unicodedata.category(ch)[0] not in "LMN":
                return None
        try:
            puny = label.encode("punycode").decode("ascii")
        except (UnicodeError, ValueError):
            return None
        out_labels.append("xn--" + puny)
    result = ".".join(out_labels)
    return result or None


def _email_domain_ascii_ldh_round29(raw):
    """Round-29 D29-P2-1 (`round29_email_domain_ascii`):
    chosen side = BOTH sides reject non-ASCII-LDH email
    domains in migration bundles. Python stdlib has no
    WHATWG domainToASCII (beStrict=false) and its Unicode
    version skews from ICU, so a verify-side UTS-46
    reimplementation cannot align with the importer's
    url::Host::parse (62/189 oracle divergences: bidi,
    CONTEXTJ, percent, emoji, ignored, folding). Exact
    alignment is only possible on the ASCII LDH subset,
    where both sides lower-case identically. IDN domains
    must arrive as punycode (xn--...), which is LDH.
    No-'@' / empty emails keep prior semantics."""
    text = _rust_trim(raw)
    if "@" not in text:
        return True
    domain = _rust_trim(text.rsplit("@", 1)[1])
    if not domain or len(domain) > 253:
        return False
    for label in domain.split("."):
        if not (1 <= len(label) <= 63):
            return False
        if label.startswith("-") or label.endswith("-"):
            return False
        if not all(c.isascii() and (c.isalnum() or c == "-")
                   for c in label):
            return False
    return True


def _normalize_email_round27(raw):
    # Mirror models::normalize_email: overall Rust trim,
    # split at LAST '@', local Unicode lower, domain trim
    # then UTS-46 non-transitional IDNA ASCII lower on
    # success, else domain trim + Unicode lower.
    # Round-28 D28-P2-1 (`round28_idna_uts46`).
    text = _rust_trim(raw)
    if "@" not in text:
        return text.lower()
    local, domain = text.rsplit("@", 1)
    domain = _rust_trim(domain)
    ascii_domain = _domain_to_ascii_round28(domain)
    if ascii_domain:
        return local.lower() + "@" + ascii_domain.lower()
    return local.lower() + "@" + domain.lower()


def _probe_round27(base, row_id, max_len, taken):
    # Mirror probe_dedup_candidate: -dup-<id> then
    # -dup-<id>-<seq>, base truncated to fit, candidate
    # owned by this row is free (re-import idempotent).
    seq = 0
    while True:
        suffix = (f"-dup-{row_id}" if seq == 0
                  else f"-dup-{row_id}-{seq}")
        keep = max(0, max_len - len(suffix))
        candidate = base[:keep] + suffix
        owner = taken.get(candidate)
        if owner is None or owner == row_id:
            return candidate
        seq += 1



_AUDIT_SENSITIVE_EXACT_ROUND28 = {
    "key", "code", "secure_path", "frontend_admin_path",
    "key_content", "cert_content", "dns_env", "psk", "auth",
    "decryption", "passwd", "pwd", "dsn", "passphrase",
    "salt", "database_url", "signing_key",
}
_AUDIT_SENSITIVE_SUFFIX_ROUND28 = (
    "_key", "_code", "_psk", "_auth")
_AUDIT_SENSITIVE_SUBSTR_ROUND28 = (
    "password", "token", "secret", "api_key",
    "authorization", "cookie", "private", "credential",
    "otp", "totp", "recovery", "signature",
)


def _audit_key_sensitive_round28(key):
    lower = _ascii_lower(str(key))
    return (
        lower in _AUDIT_SENSITIVE_EXACT_ROUND28
        or lower.startswith("auth_")
        or lower.endswith(_AUDIT_SENSITIVE_SUFFIX_ROUND28)
        or any(x in lower
               for x in _AUDIT_SENSITIVE_SUBSTR_ROUND28))


def _scrub_audit_payload_round28(value):
    """Round-28 D28-P2-8 (`round28_audit_scrub_mirror`):
    mirror sanitize_audit_payload -- loaded audit rows
    carry the importer's scrubbed stored form."""
    if isinstance(value, dict):
        return {
            k: _scrub_audit_payload_round28(v)
            for k, v in value.items()
            if not _audit_key_sensitive_round28(k)
            and not (isinstance(v, str) and (
                "PRIVATE KEY-----" in v
                or "PRIVATE KEY BLOCK" in v))
        }
    if isinstance(value, list):
        return [
            _scrub_audit_payload_round28(item)
            for item in value
            if not (isinstance(item, str) and (
                "PRIVATE KEY-----" in item
                or "PRIVATE KEY BLOCK" in item))
        ]
    if isinstance(value, str) and (
            "PRIVATE KEY-----" in value
            or "PRIVATE KEY BLOCK" in value):
        return None
    return value


def _scrub_audit_uri_round28(uri):
    """Mirror sanitize_audit_uri (Rust trim, query/fragment
    drop, secure_path segment, long token segment mask).
    Segment length is bytes in Rust."""
    path = _rust_trim(re.split(r"[?#]", uri, maxsplit=1)[0])
    segments = path.split("/")
    # Round-29 D29-P2-7 (`round29_audit_scrub_first_api`):
    # importer decides on the FIRST api segment only; a
    # later api/v1 does not rescue the shape.
    for i, seg in enumerate(segments):
        if seg == "api":
            if i + 2 < len(segments) \
                    and segments[i + 1] in ("v1", "v2") \
                    and segments[i + 2] not in ("", "{secure_path}"):
                segments[i + 2] = "{secure_path}"
            break
    out = []
    for seg in segments:
        if len(seg.encode("utf-8")) >= 24 and all(
                c.isascii() and (c.isalnum() or c in "-_.")
                for c in seg) \
                and any(c.isdigit() for c in seg) \
                and any(c.isalpha() for c in seg):
            out.append("***")
        else:
            out.append(seg)
    return "/".join(out)


def _saturating_add_round28(a, b, bits=64):
    lo, hi = -(2 ** (bits - 1)), 2 ** (bits - 1) - 1
    return max(lo, min(hi, a + b))


def _record_type_round28(row):
    raw = row.get("record_type")
    if raw is None:
        return "d"
    if not isinstance(raw, str):
        return None
    return _ascii_lower(_rust_trim(raw))


def _parse_transfer_round28(value):
    if value is None:
        return 0
    if _is_int_round22(value):
        return value
    if isinstance(value, str):
        t = _rust_trim(value)
        if not t:
            return 0
        parsed = _parse_i64_str_round21(t)
        return parsed if parsed is not None else 0
    return 0


def _aggregate_round28(kind, rows):
    """Round-28 D28-P2-4 (`round28_aggregate_mirror`):
    mirror importer aggregate_stats/stat_users/
    stat_servers -- first-occurrence order, min id,
    saturating sums, normalized record_type, truncated
    server_type, derived rate_bps. Rows with missing/
    non-positive record_at pass through (rejected later
    as importer-skipped shapes)."""
    if kind not in ("stats", "stat_users", "stat_servers"):
        return rows
    order = []
    merged = {}
    passthrough = []
    for row in rows:
        record_at = row.get("record_at")
        if not _is_int_round22(record_at) or record_at <= 0:
            passthrough.append(row)
            continue
        rtype = _record_type_round28(row)
        if kind == "stats":
            key = (rtype, record_at)
        elif kind == "stat_users":
            rate_bps = row.get("server_rate_bps")
            if not _is_int_round22(rate_bps):
                rate = row.get("server_rate")
                rate_bps = _decimal_to_bps_round26(rate) \
                    if isinstance(rate, (int, float)) \
                    and not isinstance(rate, bool) else 10000
            key = (row.get("user_id"), rate_bps, rtype,
                   record_at)
        else:
            server_type = row.get("server_type")
            server_type = server_type[:32] \
                if isinstance(server_type, str) else server_type
            key = (row.get("server_id"), server_type, rtype,
                   record_at)
        # Unhashable dirty key parts: keep row separate;
        # schema/reject stages name the defect.
        try:
            hash(key)
        except TypeError:
            passthrough.append(row)
            continue
        if key not in merged:
            rec = dict(row)
            rec["record_type"] = rtype
            if kind == "stats":
                rec["transfer_used_total"] = \
                    _parse_transfer_round28(
                        row.get("transfer_used_total"))
            elif kind == "stat_users":
                rec["server_rate_bps"] = key[1]
            else:
                rec["server_type"] = key[1]
            merged[key] = rec
            order.append(key)
            continue
        acc = merged[key]
        if _is_int_round22(row.get("id")) and \
                _is_int_round22(acc.get("id")):
            acc["id"] = min(acc["id"], row["id"])
        if kind == "stats":
            for field, bits in (
                    ("order_count", 32), ("order_total", 64),
                    ("commission_count", 32),
                    ("commission_total", 64),
                    ("paid_count", 32), ("paid_total", 64),
                    ("register_count", 32),
                    ("invite_count", 32)):
                a = acc.get(field)
                b = row.get(field)
                acc[field] = _saturating_add_round28(
                    a if _is_int_round22(a) else 0,
                    b if _is_int_round22(b) else 0, bits)
            acc["transfer_used_total"] = \
                _saturating_add_round28(
                    _parse_transfer_round28(
                        acc.get("transfer_used_total")),
                    _parse_transfer_round28(
                        row.get("transfer_used_total")))
        else:
            for field in ("u", "d"):
                a = acc.get(field)
                b = row.get(field)
                acc[field] = _saturating_add_round28(
                    a if _is_int_round22(a) else 0,
                    b if _is_int_round22(b) else 0)
    return [merged[k] for k in order] + passthrough


def _mirror_row_round27(kind, r):
    """Stored-form mirror applied to every loaded row
    (transform path and chunked path both funnel through
    _normalize_v2_rows, so this runs exactly once there;
    transform_v1_row alone also calls it for direct
    callers -- every step is idempotent)."""
    if not isinstance(r, dict):
        return r
    if kind == "admin_audit_logs":
        # Round-28 D28-P2-8 (`round28_audit_scrub_mirror`):
        # scrub first, then truncate -- the importer's order.
        if isinstance(r.get("uri"), str):
            r["uri"] = _scrub_audit_uri_round28(r["uri"])
        if "request_data" in r:
            r["request_data"] = _scrub_audit_payload_round28(
                r["request_data"])
    for field, limit in _TRUNC_ROUND27.get(kind, {}).items():
        v = r.get(field)
        if isinstance(v, str) and len(v) > limit:
            r[field] = v[:limit]
    for field, default in _NONNEG_ROUND27.get(
            kind, {}).items():
        v = r.get(field)
        if v is None:
            r[field] = default
        elif _is_int_round22(v) and v < 0:
            r[field] = 0
    # Timestamp range on chunked rows (transform already
    # ran ts_or_none; chunked rows carry raw ints).
    spec = KIND_SPECS.get(kind)
    if spec:
        for name, _col, typ in spec["fields"]:
            if typ == "ts" and name in r:
                r[name] = ts_or_none(r[name])
    if kind == "users":
        if isinstance(r.get("email"), str):
            if not _email_domain_ascii_ldh_round29(r["email"]):
                raise BundleError(
                    "users email domain is not ASCII LDH "
                    "(round29_email_domain_ascii): convert "
                    "IDN domains to punycode (xn--...) "
                    "before export/import; verify and the "
                    "importer reject this shape identically")
            r["email"] = _normalize_email_round27(r["email"])
        # Credential stored form: uuid parsed -> lowercase
        # canonical, token trimmed. Invalid forms are
        # regenerated by the importer (unpredictable), so
        # they reject at load in _reject..._round24 --
        # here only the valid stored form is mirrored.
        import uuid as _uuid27
        u = r.get("uuid")
        if isinstance(u, str) and _rust_trim(u):
            try:
                r["uuid"] = str(_uuid27.UUID(_rust_trim(u)))
            except (ValueError, AttributeError):
                pass
        t = r.get("token")
        if isinstance(t, str):
            r["token"] = _rust_trim(t)
    elif kind == "payments":
        u = r.get("uuid")
        if isinstance(u, str):
            r["uuid"] = _rust_trim(u)
    elif kind == "server_machines":
        t = r.get("token")
        if isinstance(t, str):
            r["token"] = _rust_trim(t)
    elif kind == "orders":
        # Period stored form (legacy -> new, trimmed);
        # unknown periods reject in the enum check.
        period = r.get("period")
        if isinstance(period, str):
            t = _rust_trim(period)
            if t in _NEW_PERIODS_ROUND21:
                r["period"] = t
            elif t in _PERIOD_MAP_ROUND21:
                r["period"] = _PERIOD_MAP_ROUND21[t]
        for field in ("status", "commission_status"):
            if r.get(field) is None:
                r[field] = 0
    elif kind == "gift_card_codes":
        if r.get("status") is None:
            r["status"] = 0
    elif kind == "tickets":
        for field in ("status", "reply_status"):
            if r.get(field) is None:
                r[field] = 0
    elif kind == "machine_load_history":
        for field in ("net_in_speed", "net_out_speed"):
            v = r.get(field)
            if isinstance(v, (int, float)) and not \
                    isinstance(v, bool):
                # Rust f64::round: half away from zero.
                import math as _math27
                rounded = (_math27.floor(v + 0.5) if v >= 0
                           else _math27.ceil(v - 0.5))
                r[field] = max(0, int(rounded))
    elif kind == "gift_card_usages":
        # multiplier_bps is i32 in PG; importer casts the
        # derived bps `as i32` (wrap). A directly supplied
        # out-of-i32 value wraps the same way on bind in
        # the audit shape; mirror the wrap.
        v = r.get("multiplier_bps")
        if _is_int_round22(v):
            r["multiplier_bps"] = (
                (v + 2 ** 31) % 2 ** 32) - 2 ** 31
    return r


def _mirror_probe_rewrites_round27(kinds):
    """Coupon code / order callback dedup rewrite mirror.
    Coupons: newest (highest id) keeps the code, older
    duplicates probe. Orders: ascending id, key is
    (payment_id, callback_no) after truncation, manual
    callbacks excluded (stored NULL). Bundle-internal
    owners only; target-resident owners are handled in
    _adjust_target_rows."""
    coupons = [r for r in kinds.get("coupons") or []
               if isinstance(r, dict)
               and isinstance(r.get("code"), str)
               and _is_int_round22(r.get("id"))]
    owner = {}
    for r in sorted(coupons, key=lambda x: -x["id"]):
        code = r["code"]
        if code in owner and owner[code] != r["id"]:
            r["code"] = _probe_round27(code, r["id"], 64,
                                       owner)
        owner[r["code"]] = r["id"]
    orders = [r for r in kinds.get("orders") or []
              if isinstance(r, dict)
              and _is_int_round22(r.get("id"))]
    cb_owner = {}
    for r in sorted(orders, key=lambda x: x["id"]):
        cb = r.get("callback_no")
        pid = r.get("payment_id")
        if not isinstance(cb, str) or not cb \
                or not _is_int_round22(pid) or pid <= 0:
            continue
        if _is_manual_callback(cb):
            continue
        key = (pid, cb)
        if key in cb_owner and cb_owner[key] != r["id"]:
            taken = {c: o for (p, c), o in cb_owner.items()
                     if p == pid}
            r["callback_no"] = _probe_round27(
                cb, r["id"], 255, taken)
            key = (pid, r["callback_no"])
        cb_owner[key] = r["id"]


def _normalize_v2_rows(kind, rows):
    """Fill importer-defaulted fields the bundle does not carry, so
    the hash compares the post-import state (D-M42): fresh-import
    debt/remainder/version are 0, manual_paid derives from the
    callback marker, legacy-duplicate commission flags derive from
    the (trade_no, invite_user_id) lowest-id rule."""
    # Round-20 D20-P2-1 (`round20_chunked_json_normalize`):
    # chunked JSONL rows bypass transform_v1_row, so their
    # JSON-typed fields (orders.surplus_order_ids,
    # coupons.limit_plan_ids, access_tokens.abilities,
    # admin_audit_logs.request_data, ...) never got the
    # serde number normalization the target side applies --
    # over-u64 / exponent forms false-redded. Normalize
    # every JSON field of every kind here, once. Fields a
    # kind mirror owns with different semantics are skipped
    # (servers group_ids/route_ids/tags, plans/notices
    # tags); plans prices re-normalizing is idempotent.
    # Round-21 (`round21_verify_dirty_shapes`): chunked rows
    # must be objects too (users/orders branches crashed on
    # r.get); reject like the importer instead of crashing.
    for _r in rows:
        if not isinstance(_r, dict):
            raise BundleError(
                f"{kind} row must be a JSON object, "
                f"got {type(_r).__name__}")
    _mirror_owned = {
        "servers": {"group_ids", "route_ids", "tags"},
        "plans": {"tags"},
        "notices": {"tags"},
        # Round-21: special-semantics fields, mirrored below
        # instead of generic _json_or_none.
        "coupons": {"limit_plan_ids", "limit_period"},
        "access_tokens": {"abilities"},
        "server_routes": {"match"},
    }.get(kind, set())
    _spec = KIND_SPECS.get(kind)
    if _spec:
        for _r in rows:
            if not isinstance(_r, dict):
                continue
            for _name, _col, _typ in _spec["fields"]:
                if _typ == "json" and _name not in _mirror_owned \
                        and _name in _r:
                    _r[_name] = _json_or_none(_r[_name])
            for (_k, _n), _fn in _SPECIAL_JSON_MIRRORS_ROUND21.items():
                if _k == kind and _n in _r:
                    _r[_n] = _fn(_r[_n])
            if kind in ("plans", "notices") and "tags" in _r:
                # Chunked/small kinds that did not pass
                # transform (or already string-vec: idempotent
                # for string elements).
                if not (isinstance(_r["tags"], list) and all(
                        isinstance(_x, str) for _x in _r["tags"])):
                    _r["tags"] = _normalize_json_string_vec(_r["tags"])
    # Round-21: absent abilities/match still take the importer
    # default in chunked rows (transform path sets them always).
    if kind == "access_tokens":
        for r in rows:
            if "abilities" not in r:
                r["abilities"] = ["*"]
    elif kind == "server_routes":
        for r in rows:
            if "match" not in r:
                r["match"] = []
    if kind == "users":
        for r in rows:
            # Round-29 D29-P2-3 (`round29_derived_overwrite`):
            # importer hard-codes these to 0 (not bound from
            # the bundle); a supplied value must not survive
            # into the loaded hash shape.
            for field in ("balance_debt", "commission_debt",
                          "traffic_remainder_u", "traffic_remainder_d",
                          "online_count_version"):
                r[field] = 0
            # Round-8 D8-P2-1: chunked (JSONL) rows bypass
            # transform_v1_row -- apply the same user scrub here.
            tg = r.get("telegram_id")
            if isinstance(tg, int) and tg <= 0:
                r["telegram_id"] = None
            for field in ("discount", "commission_rate"):
                v = r.get(field)
                if isinstance(v, int) and not isinstance(v, bool):
                    r[field] = max(0, min(100, v))
            for field in ("speed_limit", "device_limit"):
                if isinstance(r.get(field), int) and r[field] < 0:
                    r[field] = None
            # Round-26 D26-P2-7: chunked users get the same
            # defaults/last_login_ip mirror as transform.
            if isinstance(r.get("last_login_ip"), int) \
                    and not isinstance(r.get("last_login_ip"), bool):
                r["last_login_ip"] = ip_int_to_dotted(
                    r["last_login_ip"])
            for flag, default in (
                    ("commission_auto_check", True),
                    ("remind_expire", True),
                    ("remind_traffic", True)):
                if r.get(flag) is None:
                    r[flag] = default
            for flag in ("banned", "is_admin", "is_staff"):
                if r.get(flag) is None:
                    r[flag] = False
            for field in ("commission_type", "online_count",
                          "reset_count"):
                if r.get(field) is None:
                    r[field] = 0
    elif kind == "gift_card_usages":
        # Round-26 D26-P2-7: multiplier_applied -> bps.
        for r in rows:
            if r.get("multiplier_bps") is None:
                m = r.get("multiplier_applied")
                r["multiplier_bps"] = (
                    _decimal_to_bps_round26(m) if isinstance(
                        m, (int, float))
                    and not isinstance(m, bool) else 10000)
    elif kind == "machine_load_history":
        for r in rows:
            if r.get("cpu_bps") is None:
                c = r.get("cpu")
                r["cpu_bps"] = (
                    _percent_to_bps_round26(c) if isinstance(
                        c, (int, float))
                    and not isinstance(c, bool) else 0)
            if _is_int_round22(r.get("cpu_bps")):
                r["cpu_bps"] = max(0, min(10000, r["cpu_bps"]))
    elif kind == "stat_users":
        for r in rows:
            if r.get("server_rate_bps") is None:
                rate = r.get("server_rate")
                if isinstance(rate, (int, float)) \
                        and not isinstance(rate, bool):
                    r["server_rate_bps"] = \
                        _decimal_to_bps_round26(rate)
    elif kind == "servers":
        # Round-16 D16-P2-4: chunked rows get the FULL shared
        # server mirror (shapes/rate/port/defaults), not just
        # type/code/mux.
        for r in rows:
            _mirror_server_row_round16(
                r, r.get("type"), r.get("rate"), r.get("rate_bps"))
    elif kind == "payments":
        for r in rows:
            _mirror_payment_row(r, r)
    elif kind == "coupons":
        for r in rows:
            _mirror_coupon_row(r)
    elif kind == "gift_card_templates":
        for r in rows:
            _mirror_gift_template_row(r, r)
    elif kind == "orders":
        for r in rows:
            r["manual_paid"] = _is_manual_callback(r.get("callback_no"))
            # Round-17 D17-P2-3: importer unwrap_or(0) fields.
            for field in ("status", "commission_status",
                          "total_amount", "commission_balance"):
                if r.get(field) is None:
                    r[field] = 0
    elif kind == "commission_logs":
        seen = {}
        # Round-21: mixed-type ids crashed the sort key
        # comparison; canon_json keys always compare.
        for r in sorted(rows, key=lambda x: (x.get("id") is None,
                                             _id_sort_key_round21(
                                                 x.get("id")))):
            # Round-29 D29-P2-3: derived from lowest id per
            # (trade_no, invite_user_id); supplied flags are
            # overwritten, and every row registers in seen.
            # Round-20 D20-P2-1: dirty list/dict trade_no or
            # invite_user_id crashed as unhashable dict key.
            # Round-30 D30-P2-2 (`round30_commission_trunc_key`):
            # importer truncates trade_no to 36 chars BEFORE
            # keying; mirror that or truncation-colliding
            # rows derive double-false here, true there.
            _tn = r.get("trade_no")
            if isinstance(_tn, str):
                _tn = _tn[:36]
            key = (canon_json(_tn),
                   canon_json(r.get("invite_user_id")))
            r["is_legacy_duplicate"] = key in seen
            seen.setdefault(key, r.get("id"))
    # Round-28 D28-P2-4 (`round28_aggregate_mirror`):
    # merge before non-negative clamping so a negative +
    # positive pair sums like the importer, then clamps.
    rows = _aggregate_round28(kind, rows)
    for _r in rows:
        _mirror_row_round27(kind, _r)
    return rows


def _mirror_order_coupon_deducted(kinds):
    """Round-11 D observation + Round-16 D16-P2-1
    (`round16_coupon_marker_mirror`): orders.coupon_limit_deducted
    is importer-derived (finite-limit coupon + status 0/1/3/4,
    matching the importer and migration 00007), not a
    bundle field. Fill it once coupons are known so the hash
    covers it; without a coupons kind every order is False,
    matching an importer run with no finite coupon present."""
    orders = kinds.get("orders")
    if not orders:
        return
    # Round-21 (`round21_verify_dirty_shapes`): unhashable
    # coupon id / coupon_id (list/dict) crashed set build and
    # membership; canon_json keys compare across kinds safely.
    finite = {canon_json(r.get("id"))
              for r in kinds.get("coupons") or []
              if isinstance(r, dict) and r.get("limit_use") is not None}
    for r in orders:
        if not isinstance(r, dict):
            continue
        r["coupon_limit_deducted"] = bool(
            canon_json(r.get("coupon_id")) in finite
            and r.get("status") in (0, 1, 3, 4))

_RETENTION_FIELDS_ROUND29 = {
    "stat_users": "record_at",
    "stat_servers": "record_at",
    "admin_audit_logs": "created_at",
    "machine_load_history": "recorded_at",
}


def _derived_retention_cutoff_round29(kind, exported_at):
    """Round-29 D29-P2-4 (`round29_retention_derived`):
    importer derivation verbatim (ops_cli retention_cutoff):
    stat_users 7 DAYS (not 2 months), stat_servers 2
    calendar months, audit 3 calendar months, machine
    24h. No grace: load rejection and check stage use the
    exact epoch the importer applies."""
    if exported_at is None:
        return None
    try:
        if kind == "stat_users":
            return exported_at - 7 * 86400
        if kind == "stat_servers":
            return sub_months(exported_at, 2)
        if kind == "admin_audit_logs":
            return sub_months(exported_at, 3)
        if kind == "machine_load_history":
            return exported_at - 86400
    except (OverflowError, OSError, ValueError):
        return exported_at
    return None


def _effective_retention_cutoffs_round29(explicit, exported_at):
    """{kind: epoch|None-keep-all|'anchor-missing'}.
    Explicit null = keep all; explicit representable epoch
    verbatim; explicit unrepresentable/non-numeric and
    absent kinds fall through to the derived rule (importer
    verbatim). Derived without an exported_at anchor is
    'anchor-missing': the importer would anchor at import
    time, which verify cannot know, so both sides reject
    retention rows in that shape (chosen side)."""
    out = {}
    explicit = explicit if isinstance(explicit, dict) else {}
    for kind in _RETENTION_FIELDS_ROUND29:
        if kind in explicit:
            cutoff = explicit[kind]
            if cutoff is None:
                out[kind] = None
                continue
            epoch = None
            if _is_int_round22(cutoff):
                epoch = cutoff
            elif isinstance(cutoff, float) and cutoff == cutoff \
                    and abs(cutoff) < 2 ** 63:
                epoch = int(cutoff)
            if epoch is not None and -62167219200 <= epoch \
                    <= 253402300799:
                out[kind] = epoch
                continue
        derived = _derived_retention_cutoff_round29(
            kind, exported_at)
        out[kind] = derived if derived is not None \
            else "anchor-missing"
    return out


def _reject_duplicate_ids_round24(kinds, retention_cutoffs_round28=None,
                                  exported_at_epoch_round29=None):
    """Round-24: same kind + same int id twice -- the importer
    upserts, silently overwriting one row. Exporter primary
    keys are unique, so this is hand-made/corrupt only.
    Round-26 D26-P2-2 (`round26_verify_importer_parity8`):
    mirror the importer's full validate_bundle_uniqueness
    precheck (non-positive ids, normalized unique keys) at
    load, so verify-green no longer aborts at import."""
    problems = []
    for kind, rows in kinds.items():
        spec = KIND_SPECS.get(kind)
        if not spec or spec.get("id_col") != "id" or not rows:
            continue
        if kind == "users":
            continue  # user ids: only positive ids preserved
        seen = set()
        for r in rows:
            if isinstance(r, dict) and _is_int_round22(r.get("id")):
                if r["id"] <= 0 and not (
                        kind == "plans" and r["id"] == 0
                        and r.get("name") == "已删除套餐"):
                    # Sentinel-shaped plan id 0 is the
                    # verify fixture/target contract; any
                    # other non-positive id aborts import.
                    problems.append(
                        f"{kind} non-positive id {r['id']}")
                if r["id"] in seen:
                    raise BundleError(
                        f"bundle kind {kind!r} carries duplicate "
                        f"id {r['id']}; import would silently "
                        "overwrite one row")
                seen.add(r["id"])

    def check_keys(label, keys, include_empty_round28=False):
        # Round-28 D28-P2-5 (`round28_empty_unique_keys`):
        # empty string is a real unique key for invite/gift
        # codes, trade_no and template names -- duplicate
        # empties abort in PG; a single empty stays legal.
        seen = set()
        dup = 0
        for key in keys:
            if not key and not include_empty_round28:
                continue
            if key in seen:
                dup += 1
            else:
                seen.add(key)
        if dup:
            problems.append(f"{label} x{dup}")

    def trunc(v, n):
        return v[:n] if isinstance(v, str) else ""

    for kind in ("mail_templates", "subscribe_templates"):
        check_keys(
            f"{kind} duplicate name (truncated)",
            [trunc(r.get("name"), 64)
             for r in kinds.get(kind) or []
             if isinstance(r, dict)],
            include_empty_round28=True)
    check_keys(
        "orders duplicate trade_no (truncated)",
        [trunc(r.get("trade_no"), 36)
         for r in kinds.get("orders") or []
         if isinstance(r, dict)],
        include_empty_round28=True)
    check_keys(
        "access_tokens duplicate token",
        [r.get("token") if isinstance(r.get("token"), str)
         else ""
         for r in kinds.get("access_tokens") or []
         if isinstance(r, dict)])

    def canon_type(v):
        t = _ascii_lower(_rust_trim(v)) \
            if isinstance(v, str) else ""
        return {"hysteria2": "hysteria",
                "v2ray": "vmess"}.get(t, t)

    server_keys = []
    for r in kinds.get("servers") or []:
        if not isinstance(r, dict):
            continue
        code = r.get("code")
        if isinstance(code, str) and _rust_trim(code):
            server_keys.append(
                canon_type(r.get("type")) + "\x01" + code)
    check_keys("servers duplicate (type,code)", server_keys)

    # Users: positive id / normalized email / uuid / token /
    # telegram>0, email length (importer precheck verbatim).
    import re as _re
    import uuid as _uuid
    seen_id, seen_email, seen_uuid = set(), set(), set()
    seen_token, seen_tg = set(), set()
    for r in kinds.get("users") or []:
        if not isinstance(r, dict):
            continue
        uid = r.get("id")
        if _is_int_round22(uid) and uid > 0:
            if uid in seen_id:
                problems.append(f"users duplicate id {uid}")
            seen_id.add(uid)
        email_raw = r.get("email")
        # Round-28 D28-P2-4 (`round28_skip_mirror`):
        # importer silently skips missing/non-string/
        # empty-normalized email users; verify rejects.
        if not isinstance(email_raw, str) or not \
                _normalize_email_round27(email_raw):
            problems.append("users missing/empty email")
        if isinstance(email_raw, str):
            # Round-27 D27-P2-4: full normalize_email mirror
            # (IDNA domain, Unicode local lower); loaded row
            # already carries it, re-normalizing is
            # idempotent and covers direct callers.
            email = _normalize_email_round27(email_raw)
            if len(email) > 64:
                problems.append("users email over 64 chars")
            if email:
                if email in seen_email:
                    problems.append(
                        f"users duplicate email {email}")
                seen_email.add(email)
        uuid_raw = r.get("uuid")
        if isinstance(uuid_raw, str) and _rust_trim(uuid_raw):
            trimmed = _rust_trim(uuid_raw)
            try:
                norm_uuid = str(_uuid.UUID(trimmed))
            except (ValueError, AttributeError):
                norm_uuid = _ascii_lower(trimmed)
            if norm_uuid in seen_uuid:
                problems.append("users duplicate uuid")
            seen_uuid.add(norm_uuid)
            # Round-27 D27-P2-4: invalid uuid/token are
            # regenerated by the importer and are not in
            # the users hash field list -- explicitly
            # unverifiable, not a load rejection (real
            # exporter bundles carry such legacy rows).
        token = r.get("token")
        if isinstance(token, str):
            token = _rust_trim(token)
            if len(token) == 32 and _re.fullmatch(
                    r"[0-9a-fA-F]{32}", token):
                if token in seen_token:
                    problems.append("users duplicate token")
                seen_token.add(token)
        tg = r.get("telegram_id")
        if _is_int_round22(tg) and tg > 0:
            if tg in seen_tg:
                problems.append(
                    "users duplicate telegram_id")
            seen_tg.add(tg)
    # Round-27 D27-P2-3/5 (`round27_verify_importer_parity9`)
    # Owner-map unique keys (stored form: truncated codes,
    # trimmed uuid/token).
    check_keys(
        "invite_codes duplicate code (truncated)",
        [trunc(r.get("code"), 32)
         for r in kinds.get("invite_codes") or []
         if isinstance(r, dict)],
        include_empty_round28=True)
    check_keys(
        "gift_card_codes duplicate code (truncated)",
        [trunc(r.get("code"), 32)
         for r in kinds.get("gift_card_codes") or []
         if isinstance(r, dict)],
        include_empty_round28=True)
    check_keys(
        "payments duplicate uuid (trimmed)",
        [_rust_trim(r["uuid"]) if isinstance(r.get("uuid"), str)
         else "" for r in kinds.get("payments") or []
         if isinstance(r, dict)])
    check_keys(
        "server_machines duplicate token (trimmed)",
        [_rust_trim(r["token"]) if isinstance(r.get("token"), str)
         else "" for r in kinds.get("server_machines") or []
         if isinstance(r, dict)])
    for r in kinds.get("server_machines") or []:
        if isinstance(r, dict) and isinstance(
                r.get("token"), str) and not _rust_trim(
                r["token"]):
            problems.append("server_machines empty token")
    # payments missing/empty uuid: importer regenerates;
    # _adjust_target_rows blanks it (unverifiable value).
    # Enums (importer invalid_enum aborts).
    def _enum(kind, field, lo, hi, default=None):
        for r in kinds.get(kind) or []:
            if not isinstance(r, dict):
                continue
            v = r.get(field)
            if v is None:
                v = default
            if v is None or not _is_int_round22(v) \
                    or not (lo <= v <= hi):
                problems.append(
                    f"{kind} invalid {field} {v!r}")
    _enum("coupons", "type", 1, 2)
    _enum("orders", "type", 1, 4)
    _enum("orders", "status", 0, 4, default=0)
    _enum("orders", "commission_status", 0, 3, default=0)
    _enum("gift_card_templates", "type", 1, 10)
    _enum("gift_card_codes", "status", 0, 3, default=0)
    _enum("tickets", "status", 0, 1, default=0)
    _enum("tickets", "reply_status", 0, 1, default=0)
    for r in kinds.get("orders") or []:
        if isinstance(r, dict):
            period = r.get("period")
            if not isinstance(period, str) or \
                    _rust_trim(period) not in \
                    _NEW_PERIODS_ROUND21:
                problems.append(
                    f"orders invalid period {period!r}")
    # Bundle-internal FK existence for abort-class refs.
    # Only when the parent kind is present in the bundle
    # (target-resident parents remain legal); user ids
    # count positive ids only (importer preserved set).
    def _ids(kind):
        if kind not in kinds:
            return None
        out = set()
        for r in kinds.get(kind) or []:
            if isinstance(r, dict) and _is_int_round22(
                    r.get("id")) and r["id"] > 0:
                out.add(r["id"])
        return out
    _fk = [
        ("invite_codes", "user_id", "users"),
        ("orders", "user_id", "users"),
        ("commission_logs", "invite_user_id", "users"),
        ("commission_logs", "user_id", "users"),
        ("gift_card_codes", "template_id",
         "gift_card_templates"),
        ("gift_card_usages", "code_id", "gift_card_codes"),
        ("gift_card_usages", "template_id",
         "gift_card_templates"),
        ("gift_card_usages", "user_id", "users"),
        ("tickets", "user_id", "users"),
        ("ticket_messages", "user_id", "users"),
        ("ticket_messages", "ticket_id", "tickets"),
        ("plans", "group_id", "server_groups"),
    ]
    for child, field, parent in _fk:
        parent_ids = _ids(parent)
        if parent_ids is None or child not in kinds:
            continue
        for r in kinds.get(child) or []:
            if not isinstance(r, dict):
                continue
            v = r.get(field)
            # plans.group_id binds verbatim (0/null shapes
            # are schema-owned); other abort FKs are
            # NOT NULL ids.
            if child == "plans" and not _is_int_round22(v):
                continue
            if not _is_int_round22(v) or v not in parent_ids:
                problems.append(
                    f"{child} dangling {field} {v!r} "
                    f"(no {parent} row in bundle)")
    # Round-28 D28-P2-2/3/4/5 (`round28_varchar_nul` +
    # `round28_check_nonneg` + `round28_skip_mirror` +
    # `round28_empty_unique_keys`): shapes the importer
    # aborts on in PG or silently skips reject at load.
    _varchar_round28 = {
        "plans": {"name": 255},
        "server_groups": {"name": 255},
        "server_routes": {"remarks": 255, "action": 32,
                          "action_value": 255},
        "server_machines": {"name": 255, "token": 64},
        "servers": {"name": 255, "host": 255, "code": 64,
                    "type": 32, "port": 32},
        "payments": {"uuid": 36, "payment": 32},
        "users": {"password": 255, "password_algo": 16,
                  "password_salt": 32, "last_login_ip": 128},
        "settings": {"name": 128, "group": 64, "type": 32},
        "access_tokens": {"token": 64},
    }
    for kind, fields in _varchar_round28.items():
        for r in kinds.get(kind) or []:
            if not isinstance(r, dict):
                continue
            for field, limit in fields.items():
                v = r.get(field)
                if isinstance(v, str) and len(v) > limit:
                    problems.append(
                        f"{kind}.{field} over varchar({limit})")
    def _has_nul_round28(value):
        # Round-29 D29-P2-2 (`round29_nul_iterative`): no
        # depth cap (serde accepts nesting to 128; the old
        # depth>40 silent pass let a deep NUL reach PG
        # jsonb). Iterative stack, no recursion limit.
        stack = [value]
        while stack:
            cur = stack.pop()
            if isinstance(cur, str):
                if "\x00" in cur:
                    return True
            elif isinstance(cur, dict):
                for k, v in cur.items():
                    if isinstance(k, str) and "\x00" in k:
                        return True
                    stack.append(v)
            elif isinstance(cur, list):
                stack.extend(cur)
        return False
    for kind, rows in kinds.items():
        spec = KIND_SPECS.get(kind)
        if not spec:
            continue
        known = {name for name, _c, _t in spec["fields"]}
        known |= {"password", "password_algo",
                  "password_salt", "uuid", "token",
                  "record_type", "server_rate", "cpu",
                  "multiplier_applied", "rate",
                  "month_price", "quarter_price",
                  "half_year_price", "year_price",
                  "two_year_price", "three_year_price",
                  "onetime_price", "reset_price",
                  "refund_amount", "tokenable_type"}
        for r in rows or []:
            if not isinstance(r, dict):
                continue
            for field in known:
                if field in r and _has_nul_round28(r[field]):
                    problems.append(
                        f"{kind}.{field} contains NUL")
    _check_nonneg_round28 = {
        "users": ("balance", "commission_balance", "u", "d",
                  "transfer_enable"),
        "orders": ("total_amount", "commission_balance",
                   "handling_amount", "balance_amount"),
    }
    for kind, fields in _check_nonneg_round28.items():
        for r in kinds.get(kind) or []:
            if not isinstance(r, dict):
                continue
            for field in fields:
                v = r.get(field)
                if _is_int_round22(v) and v < 0:
                    problems.append(
                        f"{kind}.{field} negative (CHECK)")
    # record_type / key timestamps / ownerless / retention.
    for kind in ("stats", "stat_users", "stat_servers"):
        for r in kinds.get(kind) or []:
            if not isinstance(r, dict):
                continue
            if _record_type_round28(r) not in ("d", "m"):
                problems.append(
                    f"{kind} invalid record_type "
                    f"{r.get('record_type')!r}")
    _key_ts_round28 = {
        "stats": "record_at", "stat_users": "record_at",
        "stat_servers": "record_at",
        "traffic_reset_logs": "reset_time",
        "admin_audit_logs": "created_at",
        "machine_load_history": "recorded_at",
    }
    for kind, field in _key_ts_round28.items():
        for r in kinds.get(kind) or []:
            if isinstance(r, dict) and r.get(field) is None:
                problems.append(
                    f"{kind} missing key timestamp {field}")
    _owner_round28 = [
        ("stat_users", "user_id", "users"),
        ("traffic_reset_logs", "user_id", "users"),
        ("access_tokens", "tokenable_id", "users"),
        ("stat_servers", "server_id", "servers"),
        ("machine_load_history", "machine_id",
         "server_machines"),
    ]
    for child, field, parent in _owner_round28:
        parent_ids = _ids(parent)
        if parent_ids is None or child not in kinds:
            continue
        for r in kinds.get(child) or []:
            if not isinstance(r, dict):
                continue
            v = r.get(field)
            if not _is_int_round22(v) or v not in parent_ids:
                problems.append(
                    f"{child} ownerless {field} {v!r} "
                    f"(no {parent} row in bundle)")
    for r in kinds.get("access_tokens") or []:
        if not isinstance(r, dict):
            continue
        tt = r.get("tokenable_type")
        if not isinstance(tt, str) or \
                _rust_trim(tt) != "App\\Models\\User":
            problems.append(
                "access_tokens non-User tokenable_type")
        token = r.get("token")
        if not isinstance(token, str) or not _rust_trim(token):
            problems.append("access_tokens empty token")
    # Round-29 D29-P2-4: effective cutoffs incl. derived
    # absent kinds; anchor-missing with rows rejects.
    _effective_round29 = _effective_retention_cutoffs_round29(
        retention_cutoffs_round28, exported_at_epoch_round29)
    for kind, field in _RETENTION_FIELDS_ROUND29.items():
        cutoff_epoch = _effective_round29.get(kind)
        rows = kinds.get(kind) or []
        if cutoff_epoch == "anchor-missing":
            if rows:
                problems.append(
                    f"{kind} rows with no retention_cutoffs "
                    "entry and no exported_at anchor "
                    "(round29_retention_derived): declare "
                    "retention_cutoffs (null = keep all) or "
                    "exported_at")
            continue
        if cutoff_epoch is None:
            continue
        for r in rows:
            if not isinstance(r, dict):
                continue
            v = r.get(field)
            if _is_int_round22(v) and v < cutoff_epoch:
                problems.append(
                    f"{kind} row before retention cutoff")
    if problems:
        raise BundleError(
            "bundle carries duplicate/non-positive unique "
            "keys the importer precheck aborts on: "
            + "; ".join(sorted(set(problems))))


def load_bundle(path: Path):
    """Returns (version, manifest_or_None, kinds) where kinds maps
    kind -> list of bundle-side rows already in canonical (PG-ready) form.
    v1: a single JSON file. v2: a directory with manifest.json."""
    if path.is_file():
        try:
            data = _loads_serde_round18(
                path.read_text(encoding="utf-8"),
                dup_mode_round28="bundle")
        except (ValueError, OSError) as exc:
            raise BundleError(f"cannot parse bundle file {path}: {exc}")
        if not isinstance(data, dict):
            raise BundleError("v1 bundle must be a JSON object")
        _known_v1 = {spec.get("bundle_key", kind)
                     for kind, spec in KIND_SPECS.items()}
        _known_v1 |= {"settings_meta", "plugins",
                      "retention_cutoffs", "exported_at_epoch"}
        _unknown_v1 = sorted(set(data) - _known_v1)
        if _unknown_v1:
            raise BundleError(
                "v1 bundle carries unknown top-level "
                f"key(s) {_unknown_v1}; rows there would "
                "be silently dropped")
        _check_settings_meta_round25(data, "bundle file")
        kinds = {}
        for kind, spec in KIND_SPECS.items():
            key = spec.get("bundle_key", kind)
            if key not in data:
                continue
            if kind == "settings":
                kinds[kind] = _settings_rows(data)
            else:
                rows = data[key]
                if not isinstance(rows, list):
                    raise BundleError(f"bundle key {key!r} must be a list")
                for _r in rows:
                    if kind in _ROW_SCHEMA_ROUND25 and not \
                            isinstance(_r, dict):
                        raise BundleError(
                            f"bundle key {key!r} rows must be "
                            "JSON objects")
                    _check_row_schema_round25(
                        kind, _r, f"bundle key {key!r}")
                if kind == "users":
                    # Round-28 D28-P2-2 (`round28_varchar_nul`):
                    # transform drops credential columns, so
                    # check the raw v1 form here.
                    for _r in rows:
                        if not isinstance(_r, dict):
                            continue
                        for _f, _lim in (
                                ("password", 255),
                                ("password_algo", 16),
                                ("password_salt", 32)):
                            _v = _r.get(_f)
                            if isinstance(_v, str) and (
                                    len(_v) > _lim
                                    or "\x00" in _v):
                                raise BundleError(
                                    f"users.{_f} over "
                                    f"varchar({_lim}) or "
                                    "contains NUL")
                kinds[kind] = _normalize_v2_rows(
                    kind, [transform_v1_row(kind, r) for r in rows])
        _mirror_probe_rewrites_round27(kinds)
        _v1_exported = data.get("exported_at_epoch")
        if _v1_exported is not None and not (
                _is_int_round22(_v1_exported)
                and -62167219200 <= _v1_exported <= 253402300799):
            raise BundleError(
                "v1 exported_at_epoch must be an integer "
                "epoch in chrono range (importer serde "
                "Option<i64> aborts otherwise)")
        _v1_cutoffs = data.get("retention_cutoffs")
        if _v1_cutoffs is not None:
            if not isinstance(_v1_cutoffs, dict) or any(
                    v is not None and not _is_int_round22(v)
                    for v in _v1_cutoffs.values()):
                raise BundleError(
                    "v1 retention_cutoffs values must be "
                    "integer epochs or null (importer serde "
                    "BTreeMap<String, Option<i64>>)")
        _reject_duplicate_ids_round24(
            kinds,
            retention_cutoffs_round28=_v1_cutoffs,
            exported_at_epoch_round29=_v1_exported)
        _mirror_order_coupon_deducted(kinds)
        return 1, None, kinds, {"bundle_file": str(path)}
    if path.is_dir():
        manifest_path = path / "manifest.json"
        if not manifest_path.is_file():
            raise BundleError(f"bundle directory {path} has no manifest.json")
        manifest = _read_json_capped(
            manifest_path, MAX_MANIFEST_BYTES, "manifest.json",
            dup_mode_round28="manifest")
        if not isinstance(manifest, dict):
            raise BundleError("manifest.json must be a JSON object")
        if not isinstance(manifest.get("kinds", {}), dict):
            raise BundleError("manifest kinds must be a JSON object")
        _check_manifest_serde_round25(manifest)
        manifest, shape = normalize_manifest(manifest)
        # Duplicate listed paths double-count rows (D-M40/D-M44).
        # Round-24 (`round24_verify_cross_file`): files[] entry
        # field types are importer-serde strict (rows: usize,
        # min/max_id: i64) -- dirty types the coverage check used
        # to ignore are rejected here, and the two file lists
        # (kinds[].files, which verify loads, vs top-level
        # files[], which the importer loads) must name the SAME
        # path set per kind. Summary-count agreement alone let
        # verify PASS file A while the importer imported file B.
        seen_paths = set()
        top_by_kind = {}
        for entry in manifest.get("files") or []:
            if not isinstance(entry, dict):
                raise BundleError(
                    "manifest files[] entries must be JSON objects")
            ekind, epath = entry.get("kind"), entry.get("path")
            if not isinstance(ekind, str) or not ekind:
                raise BundleError(
                    "manifest files[].kind must be a string")
            if not isinstance(epath, str) or not epath:
                raise BundleError(
                    "manifest files[].path must be a string")
            if entry.get("rows") is not None and not \
                    _is_nonneg_int_round22(entry["rows"]):
                raise BundleError(
                    f"manifest files[] rows for {epath} must be "
                    "a non-negative integer")
            for _f in ("min_id", "max_id"):
                if entry.get(_f) is not None and not (
                        _is_int_round22(entry[_f])
                        and -(2 ** 63) <= entry[_f] < 2 ** 63):
                    raise BundleError(
                        f"manifest files[] {_f} for {epath} must "
                        "be an i64 integer")
            if entry.get("sha256") is not None and not \
                    isinstance(entry["sha256"], str):
                raise BundleError(
                    f"manifest files[] sha256 for {epath} must "
                    "be a string")
            if epath in seen_paths:
                raise BundleError(
                    f"duplicate manifest files[] entry: {epath}")
            seen_paths.add(epath)
            top_by_kind.setdefault(ekind, set()).add(epath)
        kinds_meta_pre = manifest.get("kinds", {})
        # Same chunk claimed by two kinds (kinds side).
        claimed = {}
        for _k, _meta in kinds_meta_pre.items():
            for _f in (_meta.get("files") or []):
                if _f == "bundle.json":
                    continue
                if _f in claimed and claimed[_f] != _k:
                    raise BundleError(
                        f"manifest chunk {_f} is claimed by both "
                        f"{claimed[_f]!r} and {_k!r}")
                claimed[_f] = _k
        if "files" in manifest:
            # Round-25 shape 2: files[] present (even empty)
            # is the importer's chunk list; an empty files[]
            # beside kinds[].files declarations used to skip
            # this check, verify read the kind chunks and
            # the importer silently imported zero rows.
            # Absent files[] is the Step 4 shape, where the
            # importer derives chunks from kinds[] instead.
            for _k, _meta in kinds_meta_pre.items():
                declared = {f for f in (_meta.get("files") or [])
                            if f != "bundle.json"}
                top = {f for f in top_by_kind.get(_k, set())
                       if f != "bundle.json"}
                if declared != top:
                    raise BundleError(
                        f"manifest kind {_k!r} file list diverges: "
                        f"kinds[].files={sorted(declared)} vs "
                        f"files[]={sorted(top)}; verify and the "
                        "importer would read different files")
            for _k, _paths in top_by_kind.items():
                # Round-26 D26-P2-4: bundle.json files[]
                # entry is skipped by the importer.
                if _paths == {"bundle.json"}:
                    continue
                if _k == "quarantine":
                    q_declared = set(
                        (manifest.get("quarantine") or {})
                        .get("files") or [])
                    if {f for f in _paths if f != "bundle.json"} \
                            != q_declared:
                        raise BundleError(
                            "manifest quarantine file list "
                            "diverges between files[] and "
                            "quarantine.files")
                elif _k not in kinds_meta_pre:
                    raise BundleError(
                        f"manifest files[] declares kind {_k!r} "
                        "absent from manifest kinds")
        # retention_cutoffs: importer type is
        # map<string, Option<i64>>; dirty values abort it and
        # must not read as keep-all here.
        _rc = manifest.get("retention_cutoffs")
        if _rc is not None:
            if not isinstance(_rc, dict):
                raise BundleError(
                    "manifest retention_cutoffs must be a JSON "
                    "object")
            for _k, _v in _rc.items():
                # Round-26 D26-P2-3/6: importer parses
                # retention values tolerantly (as_i64, else
                # as_f64 truncated); out-of-i64 values fall
                # through to a derived cutoff silently.
                # Accept exactly int / finite float in i64.
                if _v is None:
                    continue
                if _is_int_round22(_v) and \
                        -(2 ** 63) <= _v < 2 ** 63:
                    continue
                if isinstance(_v, float) and _v == _v \
                        and abs(_v) < 2 ** 63:
                    continue
                raise BundleError(
                    f"manifest retention_cutoffs.{_k} must "
                    "be an i64 epoch (or finite float the "
                    "importer truncates) or null")
        # Unlisted chunk files anywhere in the tree (nested too)
        # mean the bundle on disk is not the bundle the manifest
        # describes; symlinks are never followed (D-M25/B-L9).
        listed = {e.get("path") for e in manifest.get("files") or []
                  if isinstance(e, dict)}
        for kind_meta in manifest.get("kinds", {}).values():
            listed.update(kind_meta.get("files") or [])
        listed.update((manifest.get("quarantine") or {}).get("files") or [])
        for root, dirnames, filenames in os.walk(path, followlinks=False):
            for name in dirnames + filenames:
                item = Path(root) / name
                rel = item.relative_to(path).as_posix()
                if item.is_symlink():
                    raise BundleError(
                        f"bundle entry is a symlink: {rel}")
                if name.endswith(".jsonl") and rel not in listed:
                    raise BundleError(
                        f"unlisted chunk file in bundle: {rel}")
        kinds = {}
        kinds_meta = manifest.get("kinds", {})
        # Small kinds live in bundle.json (same shape as v1).
        bundle_json = path / "bundle.json"
        small = {}
        if bundle_json.is_file():
            small = _read_json_capped(
                bundle_json, MAX_BUNDLE_JSON_BYTES, "bundle.json",
                dup_mode_round28="bundle")
            if not isinstance(small, dict):
                raise BundleError("bundle.json must be a JSON object")
            # Round-26 D26-P2-1: unknown top-level keys
            # (subscribe_logs rows, users2, mystery) were
            # silently dropped by both sides.
            _known_small = {
                _spec.get("bundle_key", _k)
                for _k, _spec in KIND_SPECS.items()}
            _known_small |= {"settings_meta", "plugins",
                             "retention_cutoffs",
                             "exported_at_epoch"}
            _unknown_small = sorted(
                set(small) - _known_small)
            if _unknown_small:
                raise BundleError(
                    "bundle.json carries unknown top-level "
                    f"key(s) {_unknown_small}; rows there "
                    "would be silently dropped")
            # Round-24: bundle.json known-kind shapes are
            # importer-serde strict regardless of declaration
            # (dict/str/list mismatches used to PASS here and
            # abort the import).
            for _k, _spec in KIND_SPECS.items():
                _key = _spec.get("bundle_key", _k)
                if _key not in small or small[_key] is None:
                    if _key in small and small[_key] is None:
                        raise BundleError(
                            f"bundle.json key {_key!r} must not "
                            "be null")
                    continue
                _raw = small[_key]
                if _k == "settings":
                    if not isinstance(_raw, dict):
                        raise BundleError(
                            "bundle.json settings must be a JSON "
                            "object")
                elif not isinstance(_raw, list):
                    raise BundleError(
                        f"bundle.json key {_key!r} must be a list")
            _check_settings_meta_round25(small, "bundle.json")
            for _k, _spec in KIND_SPECS.items():
                _key = _spec.get("bundle_key", _k)
                _raw = small.get(_key)
                if isinstance(_raw, list):
                    for _r in _raw:
                        if _k in _ROW_SCHEMA_ROUND25 and not \
                                isinstance(_r, dict):
                            raise BundleError(
                                f"bundle.json key {_key!r} rows "
                                "must be JSON objects")
                        _check_row_schema_round25(
                            _k, _r, f"bundle.json {_key!r}")
            if "plugins" in small and not isinstance(
                    small["plugins"], list):
                raise BundleError(
                    "bundle.json plugins must be a list")
            for jsonl_kind in V2_JSONL_KINDS:
                raw = small.get(jsonl_kind)
                if isinstance(raw, list) and raw:
                    raise BundleError(
                        f"bundle.json carries {len(raw)} {jsonl_kind} "
                        "row(s) that also ship as JSONL chunks; "
                        "importing both would duplicate them")
            # Round-23 (`round23_verify_coverage`): bundle.json
            # rows for a kind the manifest never declares were
            # silently unloaded/unverified (coverage hole).
            for kind, spec in KIND_SPECS.items():
                if kind in kinds_meta or kind in V2_JSONL_KINDS:
                    continue
                key = spec.get("bundle_key", kind)
                raw = small.get(key)
                if kind == "settings":
                    if isinstance(raw, dict) and raw:
                        raise BundleError(
                            "bundle.json carries settings but the "
                            "manifest declares no settings kind")
                elif isinstance(raw, list) and raw:
                    raise BundleError(
                        f"bundle.json carries {len(raw)} {kind} "
                        "row(s) but the manifest declares no "
                        f"{kind} kind; rows would go unverified")
        # Round-26 D26-P2-5: raw bundle.json counts.
        _raw_counts = {}
        for _k, _spec in KIND_SPECS.items():
            _key = _spec.get("bundle_key", _k)
            _raw = small.get(_key)
            if _k == "settings":
                if isinstance(_raw, dict):
                    _raw_counts[_k] = len(_raw)
            elif isinstance(_raw, list):
                _raw_counts[_k] = len(_raw)
        manifest["_raw_bundle_json_counts_round26"] = \
            _raw_counts
        # Round-28 D28-P2-4/6 (`round28_aggregate_mirror` +
        # `round28_manifest_subobjects`): raw (pre-merge)
        # count/min/max per kind -- manifest declarations
        # describe raw rows, loaded rows are merged form.
        _raw_kind_stats_round28 = {}
        manifest["_raw_kind_stats_round28"] = \
            _raw_kind_stats_round28
        for kind, meta in kinds_meta.items():
            if kind == "plugins":
                # Round-24: importer accepts and drops plugins;
                # align (was verify-unknown vs importer-accept).
                # Round-25: a non-bundle.json singular `file`
                # is chunk data the importer aborts on.
                if meta.get("files") or meta.get("file") not in (
                        None, "bundle.json"):
                    raise BundleError(
                        "manifest plugins kind must not declare "
                        "chunk files")
                # Round-27 D27-P2-1: exported/count rows with
                # no bundle.json declaration were silently
                # discarded by both sides. Declared total
                # must match bundle.json plugins rows (0 when
                # absent) or reject.
                _declared = meta.get("count")
                _actual_plugins = len(small.get("plugins") or []) \
                    if isinstance(small.get("plugins"), list) else 0
                if _is_int_round22(_declared) and \
                        _declared != _actual_plugins:
                    raise BundleError(
                        f"manifest plugins declares "
                        f"{_declared} row(s) but bundle.json "
                        f"carries {_actual_plugins}; declared "
                        "rows would be silently dropped")
                continue
            if kind not in KIND_SPECS:
                # Align with the importer, which aborts on unknown
                # kinds (D-M44): a verify PASS must not cover data
                # the import would refuse.
                raise BundleError(
                    f"manifest declares unknown kind {kind!r}")
            files = meta.get("files") or []
            if kind in SUBSCRIBE_DROP_KINDS_ROUND24:
                # Empty declaration = real exporter shape; any
                # data declaration is importer-abort data.
                _cnt = meta.get("count")
                _rows_bj = meta.get("rows_in_bundle_json")
                if files or meta.get("file") is not None \
                        or meta.get("sha256") is not None \
                        or meta.get("min_id") is not None \
                        or meta.get("max_id") is not None \
                        or (_is_int_round22(_cnt) and _cnt > 0) \
                        or (_is_int_round22(_rows_bj)
                            and _rows_bj > 0):
                    raise BundleError(
                        f"manifest declares chunk data for "
                        f"dropped kind {kind!r}; the importer "
                        "aborts on it")
                # Round-27 D27-P2-1: subscribe tallies must
                # reconcile (exporter: source == dropped_
                # other); a bare source:5 declared rows
                # nobody accounted for.
                _tallies = meta.get("tallies")
                if isinstance(_tallies, dict):
                    _accounted = sum(
                        _tallies.get(f) or 0 for f in (
                            "exported", "quarantined",
                            "dropped_retention",
                            "dropped_other", "malformed",
                            "resumed", "merged")
                        if _is_int_round22(_tallies.get(f)))
                    _source = _tallies.get("source")
                    if _is_int_round22(_source) and \
                            "source" not in (_tallies.get(
                                "_missing") or []) and \
                            _source != _accounted:
                        raise BundleError(
                            f"manifest dropped kind {kind!r} "
                            f"tallies do not reconcile: "
                            f"source={_source} accounted="
                            f"{_accounted}")
                kinds[kind] = []
                continue
            if kind in BUNDLE_JSON_KINDS_ROUND24:
                _extra = [f for f in files if f != "bundle.json"]
                if _extra:
                    raise BundleError(
                        f"manifest small kind {kind!r} lists "
                        f"non-bundle.json file(s) {_extra}; the "
                        "importer reads them as chunks and aborts")
                if "bundle.json" not in files and \
                        meta.get("file") != "bundle.json":
                    # Round-25 shape 1: an empty/incomplete
                    # small-kind declaration beside bundle.json
                    # rows verified zero rows while the
                    # importer imported them unchecked.
                    # Round-26: singular file:"bundle.json"
                    # (importer-accepted) also declares it.
                    raise BundleError(
                        f"manifest small kind {kind!r} does not "
                        "declare bundle.json; its bundle.json "
                        "rows would go unverified")
            elif "bundle.json" in files:
                raise BundleError(
                    f"manifest JSONL kind {kind!r} lists "
                    "bundle.json; chunk files would go unread")
            if "bundle.json" in files or \
                    meta.get("file") == "bundle.json":
                key = KIND_SPECS[kind].get("bundle_key", kind)
                raw = small.get(key, [])
                if kind == "settings":
                    rows = _settings_rows(small)
                else:
                    if not isinstance(raw, list):
                        raise BundleError(
                            f"bundle.json key {key!r} must be a list")
                    rows = _normalize_v2_rows(
                        kind, [transform_v1_row(kind, r) for r in raw])
                _raw_ids = [
                    r.get("id") for r in (
                        raw if isinstance(raw, list) else [])
                    if isinstance(r, dict)
                    and _is_int_round22(r.get("id"))]
                _raw_kind_stats_round28[kind] = {
                    "count": _raw_counts.get(
                        kind, len(rows)),
                    "min_id": min(_raw_ids) if _raw_ids else None,
                    "max_id": max(_raw_ids) if _raw_ids else None,
                }
                meta["_raw_count_round28"] = \
                    _raw_kind_stats_round28[kind]["count"]
                kinds[kind] = rows
                continue
            # JSONL kind: every listed chunk file in order. An empty
            # `files` list is a legitimate empty kind (the exporter
            # emits one for every kind, even with zero rows) -- NOT an
            # error; the old loader raised here, which is exactly the
            # `admin_audit_logs` failure on real exporter bundles.
            rows = []
            for fname in files:
                rel = Path(fname)
                if rel.is_absolute() or ".." in rel.parts:
                    raise BundleError(
                        f"manifest kind {kind!r} path escapes the "
                        f"bundle: {fname}")
                fpath = path / rel
                try:
                    is_link = fpath.is_symlink()
                except (OSError, ValueError):
                    is_link = False
                if is_link or not _is_file_round22(fpath):
                    raise BundleError(
                        f"manifest kind {kind!r} file missing: {fname}")
                try:
                    text = fpath.read_bytes().decode("utf-8")
                except (UnicodeDecodeError, OSError) as exc:
                    raise BundleError(
                        f"{fname}: cannot read as UTF-8: {exc}")
                if True:
                    for lineno, raw_line in enumerate(
                            _jsonl_lines_round25(text), 1):
                        if len(raw_line.encode("utf-8")) > \
                                MAX_JSONL_LINE_BYTES:
                            raise BundleError(
                                f"{fname}:{lineno}: line exceeds "
                                f"{MAX_JSONL_LINE_BYTES} bytes")
                        # Importer blank rule: all bytes ASCII
                        # whitespace (space/tab/CR/FF); an
                        # NBSP-only line is NOT blank there --
                        # it trims to empty and aborts.
                        if all(c in " \t\r\x0c"
                               for c in raw_line):
                            continue
                        line = _rust_trim_round25(raw_line)
                        try:
                            row = _loads_serde_round18(line)
                        except ValueError as exc:
                            raise BundleError(
                                f"{fname}:{lineno}: invalid JSON: {exc}")
                        if not isinstance(row, dict):
                            raise BundleError(
                                f"{fname}:{lineno}: {kind} row must "
                                f"be a JSON object, got "
                                f"{type(row).__name__}")
                        _check_row_schema_round25(
                            kind, row, f"{fname}:{lineno}")
                        if kind == "orders":
                            # Pre-2026-05-30 alias: the importer stores
                            # refund_amount as surplus_credit
                            # (surplus_credit wins; see ops_cli.rs).
                            # Canonicalize here so the hash + money checks
                            # cover the value. A literal "refund_amount"
                            # spec field would break the PG target fetch
                            # (no such column), so the value is checked
                            # via surplus_credit instead.
                            if row.get("surplus_credit") is None \
                                    and row.get("refund_amount") is not None:
                                row["surplus_credit"] = row["refund_amount"]
                        rows.append(row)
            _raw_ids = [
                r.get("id") for r in rows
                if isinstance(r, dict)
                and _is_int_round22(r.get("id"))]
            _raw_kind_stats_round28[kind] = {
                "count": len(rows),
                "min_id": min(_raw_ids) if _raw_ids else None,
                "max_id": max(_raw_ids) if _raw_ids else None,
            }
            meta["_raw_count_round28"] = len(rows)
            kinds[kind] = _normalize_v2_rows(kind, rows)
        # Round-28 D28-P2-6 (`round28_manifest_subobjects`):
        # kinds min/max declarations reconcile against raw
        # rows (empty kind must declare null when it
        # declares at all; bundle.json kinds only checked
        # when a non-null range is declared).
        for _kind, _meta in kinds_meta.items():
            if _kind not in _raw_kind_stats_round28:
                continue
            _stats = _raw_kind_stats_round28[_kind]
            for _field in ("min_id", "max_id"):
                _declared = _meta.get(_field)
                if _declared is None:
                    continue
                if _declared != _stats[_field]:
                    raise BundleError(
                        f"manifest kinds.{_kind}.{_field}="
                        f"{_declared} but raw rows hold "
                        f"{_stats[_field]}")
        # Round-24: quarantine chunk content is actually read
        # (was: listed only in files[] -> never parsed here,
        # importer aborted on invalid UTF-8/JSON).
        _q = manifest.get("quarantine") or {}
        _q_actual_round28 = {}
        _q_total_round28 = 0
        _q_files = list(_q.get("files") or [])
        if isinstance(_q.get("file"), str) and _q["file"] \
                and _q["file"] not in _q_files:
            _q_files.append(_q["file"])
        for _fname in _q_files:
            _rel = Path(_fname)
            if _rel.is_absolute() or ".." in _rel.parts:
                raise BundleError(
                    f"manifest quarantine path escapes the "
                    f"bundle: {_fname}")
            _fpath = path / _rel
            try:
                _is_link = _fpath.is_symlink()
            except (OSError, ValueError):
                _is_link = False
            if _is_link or not _is_file_round22(_fpath):
                raise BundleError(
                    f"manifest quarantine file missing: {_fname}")
            try:
                _text = _fpath.read_bytes().decode("utf-8")
            except (UnicodeDecodeError, OSError) as exc:
                raise BundleError(
                    f"{_fname}: cannot read as UTF-8: {exc}")
            for _lineno, _raw in enumerate(
                    _jsonl_lines_round25(_text), 1):
                if all(c in " \t\r\x0c" for c in _raw):
                    continue
                try:
                    _qrow = _loads_serde_round18(
                        _rust_trim_round25(_raw),
                        dup_mode_round28="quarantine")
                except ValueError as exc:
                    raise BundleError(
                        f"{_fname}:{_lineno}: invalid JSON: {exc}")
                # Importer V2QuarantineRow: object with
                # non-empty string kind and reason.
                # Round-28 D28-P2-6
                # (`round28_quarantine_reconcile`): unknown
                # keys reject; actual histogram reconciles
                # against declared reasons/count below.
                if not isinstance(_qrow, dict) or not \
                        isinstance(_qrow.get("kind"), str) \
                        or not _qrow["kind"] or not \
                        isinstance(_qrow.get("reason"), str) \
                        or not _qrow["reason"]:
                    raise BundleError(
                        f"{_fname}:{_lineno}: quarantine row "
                        "must be an object with non-empty "
                        "string kind and reason")
                _unknown_qrow = sorted(set(_qrow) - {
                    "kind", "source_id", "reason", "row"})
                if _unknown_qrow:
                    raise BundleError(
                        f"{_fname}:{_lineno}: quarantine row "
                        f"carries unknown field(s) "
                        f"{_unknown_qrow}")
                _q_total_round28 += 1
                _q_actual_round28[_qrow["reason"]] = \
                    _q_actual_round28.get(_qrow["reason"], 0) + 1
        manifest["_quarantine_actual_round28"] = \
            _q_actual_round28
        _q_declared_count = _q.get("count", 0)
        if _is_nonneg_int_round22(_q_declared_count) and \
                _q_total_round28 != _q_declared_count:
            raise BundleError(
                "manifest quarantine count="
                f"{_q_declared_count} but files hold "
                f"{_q_total_round28} row(s)")
        _q_reasons = _q.get("reasons") or {}
        if _q.get("_reasons_declared_round28") and \
                isinstance(_q_reasons, dict) and \
                _q_reasons != _q_actual_round28:
            raise BundleError(
                "manifest quarantine.reasons histogram "
                f"{_q_reasons} does not match actual "
                f"{_q_actual_round28}")
        _mirror_probe_rewrites_round27(kinds)
        _reject_duplicate_ids_round24(
            kinds,
            retention_cutoffs_round28=manifest.get(
                "retention_cutoffs"),
            exported_at_epoch_round29=_parse_exported_at_round28(
                manifest.get("exported_at")))
        _mirror_order_coupon_deducted(kinds)
        return 2, manifest, kinds, {"bundle_dir": str(path),
                                    "manifest_shape": shape}
    raise BundleError(f"bundle path does not exist: {path}")


def _is_file_round22(path) -> bool:
    """Round-22 (`round22_verify_manifest_shapes`): a dirty
    manifest path (5000-char name) raises OSError from
    is_file on some platforms; that is a missing file, not
    a crash."""
    try:
        return Path(path).is_file()
    except (OSError, ValueError):
        return False


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for block in iter(lambda: fh.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def sub_months(epoch: int, months: int) -> int:
    """Calendar-month subtraction with day clamping — the same rule the
    exporter (`tools/migrate/export_mysql.py`) and the importer
    (`sub_calendar_months` in `crates/core/src/ops_cli.rs`) use:
    2026-03-31 minus 1 month is
    2026-02-28, minus 2 months is 2026-01-31. Month arithmetic is done
    on the Asia/Shanghai wall clock, matching the exporter and the
    original PHP `strtotime('-N month')` (app timezone Asia/Shanghai).
    Only used to derive retention cutoffs for manifests without
    explicit `retention_cutoffs`."""
    import calendar
    from datetime import datetime
    from zoneinfo import ZoneInfo
    shanghai = ZoneInfo("Asia/Shanghai")
    dt = datetime.fromtimestamp(epoch, tz=shanghai)
    month = dt.month - months
    year = dt.year + (month - 1) // 12
    month = (month - 1) % 12 + 1
    day = min(dt.day, calendar.monthrange(year, month)[1])
    return int(dt.replace(year=year, month=month, day=day).timestamp())


def _id_sort_key_round21(value):
    """Numeric ids sort numerically; dirty mixed types fall
    back to canon_json text instead of crashing comparison."""
    if isinstance(value, bool) or not isinstance(value, int):
        return (1, 0, canon_json(value))
    return (0, value, "")


def bundle_rows_sorted(kind, rows):
    spec = KIND_SPECS[kind]
    id_col = spec["id_col"]
    if id_col == "name":
        return sorted(rows, key=lambda r: canon_json(r.get("name")))
    # Round-21 (`round21_verify_dirty_shapes`): mixed-type ids
    # (list/str/float beside int) crashed comparison across
    # rows; canon_json keys always compare. Integer ids sort
    # by their JSON text here -- only used to pair bundle and
    # target rows deterministically on both sides.
    return sorted(rows, key=lambda r: (r.get("id") is None,
                                       _id_sort_key_round21(r.get("id"))))


def bundle_money_sum(kind, rows, field):
    """Sum a money column over bundle rows. Dotted paths (prices.monthly)
    resolve into the JSON map; missing/NULL entries count as 0.
    Strict (D-M44): money is integer cents -- a bool, float or string
    value raises ValueError instead of being silently truncated, so a
    one-cent (or type) defect fails the gate."""
    total = 0
    for r in rows:
        if "." in field:
            base, key = field.split(".", 1)
            m = r.get(base)
            v = m.get(key) if isinstance(m, dict) else None
        else:
            v = r.get(field)
        if v is None:
            continue
        if isinstance(v, bool) or not isinstance(v, int):
            raise ValueError(
                f"{kind}.{field}: non-integer money value {v!r}")
        total += v
    return total

# ---------------------------------------------------------------------------
# Target adapters. Both expose the same interface; rows are returned as
# dicts keyed by BUNDLE field name with Python values (int/str/bool/None/
# parsed JSON), so the canonicalizer is shared and identical for both sides.
# ---------------------------------------------------------------------------

class TargetError(Exception):
    pass


def _decode_value(raw, typ):
    """Decode a target value after resolving SQL NULL at the adapter boundary."""
    if raw is None:
        return None
    if typ == "int":
        return int(raw)
    if typ == "bool":
        if isinstance(raw, bool):
            return raw
        if isinstance(raw, (int, float)):
            if raw in (0, 1):
                return bool(raw)
            raise TargetError(f"non-boolean target value {raw!r}")
        text = str(raw).strip().lower()
        if text in ("1", "t", "true"):
            return True
        if text in ("0", "f", "false"):
            return False
        raise TargetError(f"non-boolean target value {raw!r}")
    if typ == "ts":
        if isinstance(raw, (int, float)):
            return int(raw)
        s = str(raw).strip()
        try:
            return int(s)
        except ValueError:
            # ISO timestamp (sqlite stand-in storing text, or psql text)
            from datetime import datetime, timezone
            try:
                dt = datetime.fromisoformat(s.replace("Z", "+00:00"))
            except ValueError:
                # A bad timestamp is not NULL (D-L3): surfacing it as
                # None could false-pass against a bundle NULL.
                raise TargetError(f"unparseable target timestamp {s!r}")
            if dt.tzinfo is None or "T" not in s:
                # Round-26: naive/date-only/space forms are
                # rejected at load; never anchor on them.
                return None
            epoch = int(dt.timestamp())
            return epoch if 0 <= epoch <= 253402300799 else None
    if typ == "json":
        if isinstance(raw, (dict, list)):
            try:
                return _serde_number_normalize_round19(raw)
            except ValueError:
                return raw
        if isinstance(raw, (bytes, bytearray)):
            raw = bytes(raw).decode("utf-8")
        try:
            # Round-20 D20-P2-1: same serde-width loads as the
            # bundle side (parse_int/depth), not bare json.loads
            # (over-f64 integers crashed the normalizer).
            return _serde_number_normalize_round19(
                _loads_serde_round18(raw))
        except (ValueError, TypeError):
            return raw  # unparseable cell kept verbatim, like the importer
    return raw if isinstance(raw, str) else str(raw)


def _b64encode_text(sql_expr):
    # PostgreSQL wraps base64 at 76 columns; keep each cell on one psql line.
    return (f"COALESCE(replace(encode(convert_to(({sql_expr})::text, 'UTF8'), "
            f"'base64'), chr(10), ''), '{NULL_SENTINEL}')")


class PsqlTarget:
    """Postgres via the `psql` CLI. DSN from the environment only; the
    password is NEVER passed on the command line (it would be visible
    via `ps`) — it is stripped from the DSN and passed via the
    `PGPASSWORD` environment variable instead, the same shape the
    update code's `pg_dump`/`pg_restore` helpers already use. The DSN
    itself is never printed or logged."""

    kind = "postgres"

    def __init__(self, dsn):
        self.dsn = dsn
        self.psql = os.environ.get("MIGRATE_VERIFY_PSQL", "psql")
        self._proc = None

    @staticmethod
    def _uri_decode(value):
        # libpq uses percent escapes, with no form encoding of '+'.
        from urllib.parse import unquote
        if re.search(r"%(?![0-9A-Fa-f]{2})", value) or "%00" in value:
            raise ValueError("invalid percent escape in connection URI")
        try:
            return unquote(value, errors="strict")
        except UnicodeError:
            raise ValueError("invalid UTF-8 in connection URI") from None

    @staticmethod
    def _is_postgres_uri(dsn):
        return dsn.lstrip().lower().startswith(("postgresql://", "postgres://"))

    @staticmethod
    def _uri_options(dsn):
        """Return libpq URI options and a URI without either password form."""
        from urllib.parse import quote, urlencode
        decode = PsqlTarget._uri_decode
        if "\x00" in dsn:
            raise ValueError("connection parameters contain a NUL")
        scheme, address = dsn.lstrip().split("://", 1)
        location, _, raw_query = address.partition("?")
        authority, slash, dbname = location.partition("/")
        # libpq has no URI fragment and accepts comma-separated hosts, each
        # with its own optional port. Keep empty positions in both lists.
        userinfo, at, hosts = authority.rpartition("@")
        user, colon, password = userinfo.partition(":")
        values = {}
        for key, value in (("user", user), ("dbname", dbname)):
            if value:
                values[key] = decode(value)
        if colon:
            # An explicitly empty password must overwrite any inherited one.
            values["password"] = decode(password)
        names, ports = [], []
        for endpoint in hosts.split(","):
            if endpoint.startswith("["):
                host, bracket, suffix = endpoint[1:].partition("]")
                if not bracket or (suffix and not suffix.startswith(":")):
                    raise ValueError("invalid bracketed host in connection URI")
                port = suffix[1:]
            else:
                host, _, port = endpoint.partition(":")
            names.append(decode(host))
            ports.append(decode(port))
        for key, entries in (("host", names), ("port", ports)):
            combined = ",".join(entries)
            if combined:
                values[key] = combined
        safe_query = []
        for item in raw_query.split("&"):
            if item:
                key, _, value = item.partition("=")
                key, value = decode(key), decode(value)
                values[key] = value
                if key != "password":
                    safe_query.append((key, value))
        login = quote(decode(user), safe="") + at if user else ""
        safe = f"{scheme.lower()}://{login}{hosts}{slash}{dbname}"
        if safe_query:
            safe += "?" + urlencode(safe_query, quote_via=quote)
        return values, safe

    @staticmethod
    def _keyword_options(dsn):
        """Read libpq keyword parameters in order, keeping each original span."""
        whitespace = " \t\r\n\v\f"
        pos, end = 0, len(dsn)
        options = []
        while pos < end:
            if dsn[pos] in whitespace:
                pos += 1
                continue
            start = pos
            while pos < end and dsn[pos] not in whitespace + "=":
                pos += 1
            key = dsn[start:pos]
            while pos < end and dsn[pos] in whitespace:
                pos += 1
            if not key or pos == end or dsn[pos] != "=":
                raise ValueError("expected a keyword followed by '='")
            pos += 1
            while pos < end and dsn[pos] in whitespace:
                pos += 1
            quoted = pos < end and dsn[pos] == "'"
            if quoted:
                pos += 1
            value = []
            while pos < end:
                char = dsn[pos]
                if (quoted and char == "'") or (not quoted and char in whitespace):
                    break
                pos += 1
                if char == "\\":
                    if pos == end:
                        break
                    char = dsn[pos]
                    pos += 1
                value.append(char)
            if quoted:
                if pos == end:
                    raise ValueError("unterminated quoted connection parameter")
                pos += 1
            options.append((key, "".join(value), dsn[start:pos]))
        return options

    @staticmethod
    def _strip_keyword_password(options):
        safe, password = [], None
        for key, value, original in options:
            if key == "password":
                password = value
            else:
                safe.append(original)
        return " ".join(safe), password

    @staticmethod
    def _dsn_env(dsn):
        """-> (env_updates, argv_dsn_or_None). Connection parameters
        normally travel via PG* environment variables (D-M46):
        user/host/db/password in argv are visible in `ps`. Handles
        postgresql:// URLs (percent-decoded user/password, password
        also accepted as a query parameter) and keyword=value DSNs
        (quoted values with backslash escapes). Unmapped options fall
        back to passing the DSN on argv with its password stripped."""
        env = {}
        if PsqlTarget._is_postgres_uri(dsn):
            values, safe = PsqlTarget._uri_options(dsn)
            known = {"host": "PGHOST", "hostaddr": "PGHOSTADDR",
                     "port": "PGPORT", "user": "PGUSER", "dbname": "PGDATABASE",
                     "password": "PGPASSWORD", "sslmode": "PGSSLMODE",
                     "application_name": "PGAPPNAME",
                     "connect_timeout": "PGCONNECT_TIMEOUT", "options": "PGOPTIONS"}
            if any(key not in known for key in values):
                if "password" in values:
                    env["PGPASSWORD"] = values["password"]
                return env, safe
            return {known[key]: value for key, value in values.items()}, None
        if "\x00" in dsn:
            raise ValueError("connection parameters contain a NUL")
        options = PsqlTarget._keyword_options(dsn)
        known = {"host": "PGHOST", "port": "PGPORT", "user": "PGUSER",
                 "dbname": "PGDATABASE", "password": "PGPASSWORD",
                 "sslmode": "PGSSLMODE",
                 "application_name": "PGAPPNAME"}
        if all(key in known for key, *_ in options):
            return {known[key]: value for key, value, _ in options}, None
        safe, password = PsqlTarget._strip_keyword_password(options)
        if password is not None:
            env["PGPASSWORD"] = password
        return env, safe

    @staticmethod
    def _split_dsn(dsn):
        """-> (safe_dsn, password_or_None): DSN with the password
        removed (fallback path only; see _dsn_env)."""
        if PsqlTarget._is_postgres_uri(dsn):
            values, safe = PsqlTarget._uri_options(dsn)
            return safe, values.get("password")
        return PsqlTarget._strip_keyword_password(PsqlTarget._keyword_options(dsn))

    _MARKER = "__muse_verify_end__"

    def _session(self):
        """One persistent psql process inside a READ ONLY transaction
        (D-M46). Table counts, hashes and money totals share one snapshot.
        Sequence state is read at its current value outside MVCC.
        statement_timeout bounds each query."""
        if self._proc is not None:
            if self._proc.poll() is not None:
                raise TargetError("psql session ended unexpectedly")
            return self._proc
        try:
            env_updates, argv_dsn = self._dsn_env(self.dsn)
        except (ValueError, TypeError) as exc:
            raise TargetError(f"invalid DSN: {exc}")
        env = dict(os.environ)
        env.pop("MIGRATE_VERIFY_DSN", None)
        env.update(env_updates)
        argv = [self.psql]
        if argv_dsn:
            argv.extend(("-d", argv_dsn))
        argv += ["-X", "-w", "-v", "ON_ERROR_STOP=1", "-A", "-t", "-F", "\t",
                 "-P", "pager=off"]
        try:
            self._proc = subprocess.Popen(
                argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT, text=True, env=env)
        except FileNotFoundError:
            raise TargetError(
                "psql not found (set MIGRATE_VERIFY_PSQL or install "
                "postgresql-client); cannot reach Postgres")
        self._raw("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        self._raw("SET LOCAL statement_timeout = '120s'")
        return self._proc

    def _raw(self, sql, *, sensitive=False):
        proc = self._proc
        try:
            proc.stdin.write(sql.rstrip().rstrip(";") + ";\n")
            proc.stdin.write(f"\\echo {self._MARKER}\n")
            proc.stdin.flush()
        except (OSError, ValueError):
            raise TargetError("could not write to the psql session") from None
        rows = []
        while True:
            try:
                line = proc.stdout.readline()
            except (OSError, ValueError):
                raise TargetError("could not read from the psql session") from None
            if line == "":
                if sensitive:
                    raise TargetError("psql session ended while reading settings")
                raise TargetError(
                    "psql session ended unexpectedly: "
                    + " ".join(" ".join(row) for row in rows[-3:])[:500])
            line = line.rstrip("\n")
            if line == self._MARKER:
                return rows
            if line == "":
                continue
            rows.append(line.split("\t"))

    def _run(self, sql, *, sensitive=False):
        self._session()
        return self._raw(sql, sensitive=sensitive)

    def close(self):
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.poll() is None:
                try:
                    proc.stdin.write("ROLLBACK;\n\\q\n")
                    proc.stdin.flush()
                    proc.wait(timeout=10)
                except (OSError, ValueError, subprocess.TimeoutExpired):
                    try:
                        proc.kill()
                    except ProcessLookupError:
                        pass
                    proc.wait(timeout=10)
        finally:
            for pipe in (proc.stdin, proc.stdout):
                if pipe is not None:
                    try:
                        pipe.close()
                    except OSError:
                        pass

    @staticmethod
    def _q(name):
        return '"' + name.replace('"', '""') + '"'

    def _select_expr(self, col, typ):
        q = self._q(col)
        if typ in ("str", "json"):
            return _b64encode_text(q)
        if typ == "bool":
            return (f"COALESCE(CASE WHEN {q} THEN '1' ELSE '0' END, "
                    f"'{NULL_SENTINEL}')")
        if typ == "ts":
            return (f"COALESCE(EXTRACT(EPOCH FROM {q})::bigint::text, "
                    f"'{NULL_SENTINEL}')")
        return f"COALESCE({q}::text, '{NULL_SENTINEL}')"

    def _decode_row(self, fields, raw_row):
        if len(fields) != len(raw_row):
            raise TargetError("psql returned an unexpected column count")
        out = {}
        for (name, _col, typ), raw in zip(fields, raw_row):
            if raw == NULL_SENTINEL:
                raw = None
            elif typ in ("str", "json"):
                try:
                    raw = base64.b64decode(raw, validate=True).decode("utf-8")
                except (ValueError, UnicodeDecodeError):
                    raise TargetError("psql returned an invalid encoded cell") from None
            out[name] = _decode_value(raw, typ)
        return out

    def count(self, table):
        sql = f"SELECT COUNT(*) FROM {self._q(table)}"
        if table == "v2_settings":
            try:
                return int(self._run(sql, sensitive=True)[0][0])
            except (IndexError, OSError, TargetError, ValueError):
                raise TargetError("could not count target settings") from None
        rows = self._run(sql)
        return int(rows[0][0])

    def plugin_codes(self):
        """All `code` values in `v2_plugins` (R-M5: legacy rows are told
        apart from the 8 builtin seed rows by `code`)."""
        rows = self._run(f"SELECT {self._q('code')} FROM {self._q('v2_plugins')}")
        return [r[0] for r in rows]

    def sum_money(self, table, field):
        if "." in field:
            col, key = field.split(".", 1)
            expr = f"({self._q(col)}->>'{key}')::bigint"
        else:
            expr = self._q(field)
        rows = self._run(
            f"SELECT COALESCE(SUM({expr}), 0) FROM {self._q(table)}")
        return int(rows[0][0])

    def fetch_chunk(self, table, fields, id_col, first_id, last_id):
        cols = [self._select_expr(col, typ) for _n, col, typ in fields]
        where = ""
        if id_col != "name" and first_id is not None:
            where = (f" WHERE {self._q(id_col)} >= {int(first_id)}"
                     f" AND {self._q(id_col)} <= {int(last_id)}")
        order = self._q(id_col)
        sql = (f"SELECT {', '.join(cols)} FROM {self._q(table)}"
               f"{where} ORDER BY {order}")
        if table == "v2_settings":
            try:
                return [self._decode_row(fields, r)
                        for r in self._run(sql, sensitive=True)]
            except (OSError, TargetError, ValueError):
                raise TargetError("could not read target settings") from None
        return [self._decode_row(fields, r) for r in self._run(sql)]

    def sequence_ok(self, table, seq):
        max_rows = self._run(f"SELECT COALESCE(MAX(id), 0) FROM {self._q(table)}")
        max_id = int(max_rows[0][0])
        seq_rows = self._run(
            f"SELECT last_value, is_called FROM {self._q(seq)}")
        last_value, is_called = int(seq_rows[0][0]), seq_rows[0][1] == "t"
        ok = (last_value >= max_id) if is_called else (last_value > max_id)
        return ok, {"max_id": max_id, "last_value": last_value,
                    "is_called": is_called}

    def fk_violations(self, child_table, child_col, parent_table):
        rows = self._run(
            f"SELECT COUNT(*) FROM {self._q(child_table)} c "
            f"LEFT JOIN {self._q(parent_table)} p ON p.id = c.{self._q(child_col)} "
            f"WHERE c.{self._q(child_col)} IS NOT NULL AND p.id IS NULL")
        return int(rows[0][0])

    def count_before(self, table, col, cutoff_epoch):
        rows = self._run(
            f"SELECT COUNT(*) FROM {self._q(table)} "
            f"WHERE {self._q(col)} < to_timestamp({int(cutoff_epoch)})")
        return int(rows[0][0])

    def table_exists(self, table):
        rows = self._run(
            "SELECT 1 FROM information_schema.tables WHERE "
            f"table_name = '{table}' LIMIT 1")
        return bool(rows)

    def scalar(self, sql):
        rows = self._run(sql)
        return int(rows[0][0]) if rows and rows[0] else 0

    def min_ts(self, table, col):
        rows = self._run(
            f"SELECT COALESCE(EXTRACT(EPOCH FROM MIN({self._q(col)}))::bigint::text, "
            f"'{NULL_SENTINEL}') "
            f"FROM {self._q(table)}")
        v = rows[0][0]
        return None if v in (None, "", NULL_SENTINEL) else int(float(v))

    def plan_row(self, plan_id):
        rows = self._run(
            f"SELECT COALESCE(show, FALSE)::text, COALESCE(sell, FALSE)::text "
            f"FROM {self._q('v2_plan')} WHERE id = {int(plan_id)}")
        if not rows:
            return None
        return {"show": rows[0][0] == "true", "sell": rows[0][1] == "true"}

    def order_plan(self, order_id):
        rows = self._run(
            f"SELECT COALESCE(plan_id::text, '{NULL_SENTINEL}') "
            f"FROM {self._q('v2_order')} WHERE id = {int(order_id)}")
        return None if not rows or rows[0][0] == NULL_SENTINEL else int(rows[0][0])

    def orders_with_plan(self, plan_id):
        rows = self._run(
            f"SELECT COUNT(*) FROM {self._q('v2_order')} "
            f"WHERE plan_id = {int(plan_id)}")
        return int(rows[0][0])

    def row_exists(self, table, row_id):
        rows = self._run(
            f"SELECT 1 FROM {self._q(table)} WHERE id = {int(row_id)} LIMIT 1")
        return bool(rows)

    def column_exists(self, table, col):
        rows = self._run(
            "SELECT 1 FROM information_schema.columns WHERE "
            f"table_name = '{table}' AND column_name = '{col}' LIMIT 1")
        return bool(rows)

    def ticket_is_admin_violations(self):
        if not self.column_exists("v2_ticket_message", "is_admin"):
            return None
        rows = self._run(
            "SELECT COUNT(*) FROM v2_ticket_message m "
            "JOIN v2_ticket t ON t.id = m.ticket_id "
            "WHERE m.is_admin <> (m.user_id <> t.user_id)")
        return int(rows[0][0])


class SqliteTarget:
    """SQLite stand-in for tests / when no Postgres is available. The
    test harness loads the fixture bundle into tables of the same names.
    Timestamps are stored as INTEGER unix seconds, JSON as TEXT, bools as
    INTEGER 0/1 -- the same values the bundle carries, so the shared
    canonicalizer compares like-for-like. What this does NOT verify: the
    Postgres SQL in PsqlTarget, sequence state, TIMESTAMPTZ conversion,
    jsonb canonicalization, and any Postgres-only constraint. Those are
    marked UNVERIFIED in the report."""

    kind = "sqlite"

    def __init__(self, db_path):
        try:
            self.conn = sqlite3.connect(db_path)
        except (sqlite3.Error, TypeError, ValueError) as exc:
            raise TargetError(f"sqlite connect {db_path}: {exc}")
        self.conn.row_factory = sqlite3.Row

    def close(self):
        self.conn.close()

    # Round-23 D23-P2-1 (`round23_verify_coverage`): every
    # method wraps sqlite3.Error/OverflowError as TargetError
    # (unwrapped ones crashed the check stage), and id/cutoff
    # binds are i64-range-checked before binding.
    def __getattribute__(self, name):
        attr = super().__getattribute__(name)
        if name.startswith("_") or name in ("conn", "kind") \
                or not callable(attr):
            return attr
        def guarded(*args, **kwargs):
            for a in args:
                if isinstance(a, int) and not isinstance(a, bool) \
                        and not (-(2 ** 63) <= a <= 2 ** 63 - 1):
                    raise TargetError(
                        f"sqlite {name}: integer {a} outside i64")
            try:
                return attr(*args, **kwargs)
            except TargetError:
                raise
            except (sqlite3.Error, OverflowError, ValueError, TypeError) as exc:
                raise TargetError(f"sqlite {name}: {exc}")
        return guarded

    def count(self, table):
        try:
            return self.conn.execute(
                f'SELECT COUNT(*) FROM "{table}"').fetchone()[0]
        except sqlite3.Error as exc:
            raise TargetError(f"sqlite count {table}: {exc}")

    def plugin_codes(self):
        """All `code` values in `v2_plugins` (R-M5; mirrors PsqlTarget)."""
        try:
            return [r[0] for r in self.conn.execute(
                'SELECT "code" FROM "v2_plugins"').fetchall()]
        except sqlite3.Error as exc:
            raise TargetError(f"sqlite plugin_codes: {exc}")

    def sum_money(self, table, field):
        if "." in field:
            col, key = field.split(".", 1)
            expr = f"CAST(json_extract(\"{col}\", '$.{key}') AS INTEGER)"
        else:
            expr = f'"{field}"'
        try:
            row = self.conn.execute(
                f'SELECT COALESCE(SUM({expr}), 0) FROM "{table}"').fetchone()
        except sqlite3.Error as exc:
            raise TargetError(f"sqlite sum {table}.{field}: {exc}")
        return int(row[0] or 0)

    def fetch_chunk(self, table, fields, id_col, first_id, last_id):
        cols = ", ".join(f'"{c}"' for _n, c, _t in fields)
        sql = f'SELECT {cols} FROM "{table}"'
        params = []
        if id_col != "name" and first_id is not None:
            sql += f' WHERE "{id_col}" >= ? AND "{id_col}" <= ?'
            params = [first_id, last_id]
        sql += f' ORDER BY "{id_col}"'
        try:
            rows = self.conn.execute(sql, params).fetchall()
        except sqlite3.Error as exc:
            raise TargetError(f"sqlite fetch {table}: {exc}")
        out = []
        for r in rows:
            out.append({name: _decode_value(r[col], typ)
                        for name, col, typ in fields})
        return out

    def sequence_ok(self, table, seq):
        return None, {"note": "sequences are Postgres-only; not checked "
                              "against the SQLite stand-in"}

    def fk_violations(self, child_table, child_col, parent_table):
        row = self.conn.execute(
            f'SELECT COUNT(*) FROM "{child_table}" c '
            f'LEFT JOIN "{parent_table}" p ON p.id = c."{child_col}" '
            f'WHERE c."{child_col}" IS NOT NULL AND p.id IS NULL').fetchone()
        return int(row[0])

    def count_before(self, table, col, cutoff_epoch):
        row = self.conn.execute(
            f'SELECT COUNT(*) FROM "{table}" WHERE "{col}" < ?',
            (int(cutoff_epoch),)).fetchone()
        return int(row[0])

    def table_exists(self, table):
        row = self.conn.execute(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
            (table,)).fetchone()
        return row is not None

    def scalar(self, sql):
        try:
            row = self.conn.execute(sql).fetchone()
        except sqlite3.Error as exc:
            raise TargetError(f"sqlite scalar: {exc}")
        return int(row[0]) if row and row[0] is not None else 0

    def min_ts(self, table, col):
        row = self.conn.execute(
            f'SELECT MIN("{col}") FROM "{table}"').fetchone()
        v = row[0]
        return None if v is None else int(v)

    def plan_row(self, plan_id):
        row = self.conn.execute(
            'SELECT "show", "sell" FROM "v2_plan" WHERE id = ?',
            (plan_id,)).fetchone()
        if row is None:
            return None
        return {"show": bool(row[0]), "sell": bool(row[1])}

    def order_plan(self, order_id):
        row = self.conn.execute(
            'SELECT plan_id FROM "v2_order" WHERE id = ?',
            (order_id,)).fetchone()
        # Round-24: NULL plan_id is a target-data shape, not a
        # crash (int(None) TypeError used to penetrate).
        return None if row is None or row[0] is None else int(row[0])

    def orders_with_plan(self, plan_id):
        row = self.conn.execute(
            'SELECT COUNT(*) FROM "v2_order" WHERE plan_id = ?',
            (plan_id,)).fetchone()
        return int(row[0])

    def row_exists(self, table, row_id):
        row = self.conn.execute(
            f'SELECT 1 FROM "{table}" WHERE id = ? LIMIT 1',
            (row_id,)).fetchone()
        return row is not None

    def column_exists(self, table, col):
        rows = self.conn.execute(f'PRAGMA table_info("{table}")').fetchall()
        return any(r[1] == col for r in rows)

    def ticket_is_admin_violations(self):
        if not self.column_exists("v2_ticket_message", "is_admin"):
            return None
        row = self.conn.execute(
            "SELECT COUNT(*) FROM v2_ticket_message m "
            "JOIN v2_ticket t ON t.id = m.ticket_id "
            "WHERE m.is_admin <> (m.user_id <> t.user_id)").fetchone()
        return int(row[0])

# ---------------------------------------------------------------------------
# Verification engine
# ---------------------------------------------------------------------------

# Columns where the importer deliberately NULLs a dangling reference
# (bundle value kept, target NULL is correct -- see docs/migration-bundle.md).
DANGLING_OK = {
    "servers": [("machine_id", "v2_server_machine"),
                ("parent_id", "v2_server")],
    "users": [("invite_user_id", "v2_user"),
              ("parent_id", "v2_user"),
              ("group_id", "v2_server_group"),
              ("plan_id", "v2_plan")],
    # Orders (blocker-5): the importer NULLs a dangling coupon_id /
    # payment_id and counts it; the bundle keeps the value verbatim +
    # warned, so the evidence is preserved and the verifier emulates
    # the importer. This is option (b) — the bundle stays a faithful
    # copy of the source; nulling at export time (option (a)) would
    # erase the evidence of dangling references.
    "orders": [("coupon_id", "v2_coupon"),
               ("payment_id", "v2_payment"),
               # Round-27 D27-P2-5: invite ref nulls too.
               ("invite_user_id", "v2_user")],
    # Round-27 D27-P2-5 (`round27_verify_importer_parity9`):
    # nullable FKs the importer NULLs when dangling;
    # without these the post-import hash false-redded.
    "gift_card_codes": [("user_id", "v2_user")],
    "gift_card_usages": [("invite_user_id", "v2_user")],
    "tickets": [("last_reply_user_id", "v2_user")],
}


def _is_manual_callback(cb):
    """Mirror of the importer's is_manual_callback (ops_cli.rs): the
    original's manual-settlement marker `manual_operation`, or
    `manual_operation-dup-<id>` with an optional `-<seq>` tail (the
    shape the m2 dedup rewrite produces). Such a callback_no is stored
    as manual_paid=TRUE and callback_no=NULL on import."""
    if not isinstance(cb, str):
        return False
    if cb == "manual_operation":
        return True
    prefix = "manual_operation-dup-"
    if not cb.startswith(prefix):
        return False
    parts = cb[len(prefix):].split("-")
    if len(parts) not in (1, 2):
        return False
    return all(p != "" and p.isdigit() for p in parts)


class Verifier:
    def __init__(self, target=None, verify_credentials=False):
        self.target = target
        self.verify_credentials = verify_credentials
        self.checks = []
        self._orphan_plan_ids = {}
        self._extra_sentinel_plan = False

    def record(self, name, status, detail=""):
        assert status in ("pass", "fail", "skip")
        self.checks.append({"name": name, "status": status, "detail": detail})

    @property
    def failed(self):
        return [c for c in self.checks if c["status"] == "fail"]

    # -- bundle-side helpers ------------------------------------------------

    def _fields_for(self, kind, manifest_kind=None):
        spec = KIND_SPECS[kind]
        fields = list(spec["fields"])
        if manifest_kind and isinstance(manifest_kind, dict):
            declared = manifest_kind.get("hash_fields")
            if isinstance(declared, list) and declared:
                # Manifest-declared field list wins (Step 2/3 may extend
                # a kind); each entry is [field, type] or a plain field
                # name (type looked up from the built-in spec).
                by_name = {n: t for n, _c, t in fields}
                rebuilt = []
                for entry in declared:
                    # Round-22 (`round22_verify_manifest_shapes`):
                    # dirty entries fall back to the built-in
                    # spec (check_kind records the fail).
                    if isinstance(entry, (list, tuple)):
                        if (len(entry) != 2
                                or not isinstance(entry[0], str)
                                or not isinstance(entry[1], str)):
                            return fields
                        name, typ = entry[0], entry[1]
                    elif isinstance(entry, str):
                        name, typ = entry, by_name.get(entry, "str")
                    else:
                        return fields
                    rebuilt.append((name, name, typ))
                return rebuilt
        if kind == "users" and self.verify_credentials:
            creds = [("password", "password", "str"),
                     ("password_algo", "password_algo", "str"),
                     ("password_salt", "password_salt", "str"),
                     ("uuid", "uuid", "str"), ("token", "token", "str")]
            fields = fields + creds
        return fields

    def _chunk_defs(self, kind, rows, manifest_kind=None, manifest_files=None):
        """[(first_id, last_id, expected_sha256_or_None, n_rows)].

        Step 4 shape: the manifest's `chunk_hashes` (canonical-row hashes)
        define the chunks, as before. Exporter shape: no canonical chunk
        hashes exist -- only per-file SHA-256 (verified in
        check_manifest_integrity) -- so one chunk per listed file, from
        the file's min/max id in the top-level `files[]` array. A kind
        with no file entries (bundle.json kinds, empty kinds) falls back
        to a single range over the loaded rows."""
        spec = KIND_SPECS[kind]
        # Round-22 (`round22_verify_manifest_shapes`): dirty
        # chunk/file entries are ignored here and recorded
        # as fail by check_kind validation; ranges only ever
        # carry int ids so sorting/comparison cannot crash.
        if manifest_kind and isinstance(
                manifest_kind.get("chunk_hashes"), list) \
                and manifest_kind["chunk_hashes"]:
            defs = []
            for c in manifest_kind["chunk_hashes"]:
                if not isinstance(c, dict):
                    continue
                first, last = c.get("first_id"), c.get("last_id")
                if not ((first is None or _is_int_round22(first))
                        and (last is None or _is_int_round22(last))):
                    continue
                sha = c.get("sha256")
                defs.append((first, last,
                             sha if isinstance(sha, str) else None,
                             c.get("rows")))
            if defs:
                return defs
        if isinstance(manifest_files, list) and manifest_files:
            entries = [f for f in manifest_files
                       if isinstance(f, dict)
                       and f.get("kind") == kind
                       and f.get("path") != "bundle.json"]
            if entries and all(_is_int_round22(e.get("min_id"))
                               and _is_int_round22(e.get("max_id"))
                               for e in entries):
                return [(e["min_id"], e["max_id"], None, e.get("rows"))
                        for e in entries]
        if not rows:
            return [(None, None, None, 0)]
        if spec["id_col"] == "name":
            return [(None, None, None, len(rows))]
        ids = [r.get("id") for r in rows if _is_int_round22(r.get("id"))]
        if not ids:
            return [(None, None, None, len(rows))]
        return [(min(ids), max(ids), None, len(rows))]

    @staticmethod
    def _rows_in_range(kind, rows, first_id, last_id):
        spec = KIND_SPECS[kind]
        if spec["id_col"] == "name" or first_id is None:
            return rows
        if not (_is_int_round22(first_id) and _is_int_round22(last_id)):
            return rows
        return [r for r in rows
                if _is_int_round22(r.get("id"))
                and first_id <= r["id"] <= last_id]

    # -- checks -------------------------------------------------------------

    def check_manifest_integrity(self, bundle_path, manifest, kinds=None):
        if manifest is None:
            self.record("manifest.present", "skip",
                        "v1 bundle: no manifest; counts/hashes are "
                        "verified bundle-vs-target directly")
            return
        shape = manifest.get("shape", "unknown")
        self.record("manifest.shape", "pass",
                    f"{shape} manifest"
                    + (" -- exporter v2 contract (top-level files[], "
                       "per-kind exported/files)"
                       if shape == "exporter-v2" else
                       " -- Step 4-era manifest, tolerated via "
                       "normalization; NOT the exporter contract"))
        # Verify every listed file's SHA-256, deduplicated by path.
        # Exporter shape: the top-level `files[]` array carries the hash
        # per chunk file. Step 4 shape: the hash lives on the per-kind
        # entry (`sha256`), and small kinds all claim bundle.json's hash.
        # A path listed in both places is hashed once but recorded per
        # kind, so the check names stay stable across shapes.
        kinds_meta = manifest.get("kinds", {})
        if not isinstance(kinds_meta, dict):
            self.record("manifest.kinds", "fail",
                        "manifest kinds is not a JSON object")
            kinds_meta = {}
        sha_cache = {}

        def file_sha256(fpath):
            if fpath not in sha_cache:
                sha_cache[fpath] = sha256_file(bundle_path / fpath)
            return sha_cache[fpath]

        def verify_file(kind, fname, want_sha):
            # Round-22 (`round22_verify_manifest_shapes`).
            if not isinstance(fname, str) or not fname:
                self.record(f"manifest.{kind}.file", "fail",
                            "manifest declares a file entry with "
                            "no string path")
                return
            if want_sha is not None and not isinstance(want_sha, str):
                self.record(f"manifest.{kind}.sha256", "fail",
                            f"manifest sha256 for {fname} is not "
                            "a string")
                return
            if Path(fname).is_absolute() or ".." in Path(fname).parts:
                self.record(f"manifest.{kind}.file", "fail",
                            f"declared file escapes the bundle: "
                            f"{fname}")
                return
            fpath = bundle_path / fname
            if not _is_file_round22(fpath):
                self.record(f"manifest.{kind}.file", "fail",
                            f"declared file missing: {fname}")
                return
            if not want_sha:
                # R-M6: hash verification is MANDATORY for every manifest
                # entry that carries data. A missing hash fails the gate
                # — it is never silently skipped (a hash-less manifest
                # would remove even the self-consistency check).
                self.record(f"manifest.{kind}.sha256", "fail",
                            f"manifest declares no sha256 for {fname} "
                            f"(hash verification is mandatory)")
                return
            try:
                got = file_sha256(fname)
            except OSError as exc:
                self.record(f"manifest.{kind}.sha256", "fail",
                            f"cannot read {fname}: {exc}")
                return
            self.record(
                f"manifest.{kind}.sha256",
                "pass" if got == want_sha.lower() else "fail",
                f"file={fname} sha256={got[:16]}..." if got != want_sha.lower()
                else f"file={fname}")

        top_files = manifest.get("files") or []
        if not isinstance(top_files, list):
            self.record("manifest.files", "fail",
                        "manifest files is not a list")
            top_files = []
        top_by_path = {}
        for entry in top_files:
            if not isinstance(entry, dict):
                self.record("manifest.files", "fail",
                            "manifest files[] entry is not a "
                            "JSON object")
                continue
            fpath = entry.get("path")
            if isinstance(fpath, str) and fpath:
                top_by_path.setdefault(fpath, entry)
        for entry in top_files:
            if isinstance(entry, dict):
                # Round-26 D26-P2-4: importer skips a
                # bundle.json files[] entry (hash gate is
                # bundle_json_sha256 / small-kind claims).
                if entry.get("path") == "bundle.json":
                    continue
                verify_file(entry.get("kind"), entry.get("path"),
                            entry.get("sha256"))
        # Round-23 (`round23_verify_coverage`): coverage --
        # files[] kind undeclared in kinds, and declared
        # rows/min_id/max_id disagreeing with loaded rows,
        # must fail (was silent false-green).
        if kinds is not None:
            by_kind = {}
            for entry in top_files:
                if not isinstance(entry, dict):
                    continue
                ek = entry.get("kind")
                if entry.get("path") == "bundle.json" \
                        or entry.get("kind") == "quarantine":
                    continue
                if not isinstance(ek, str):
                    self.record(
                        "manifest.files.coverage", "fail",
                        "files[] kind is not a string")
                    continue
                if ek not in kinds_meta:
                    self.record(
                        f"manifest.{ek}.coverage", "fail",
                        "files[] declares a kind absent from "
                        "manifest kinds; its rows are unverified")
                    continue
                by_kind.setdefault(ek, []).append(entry)
            _raw_stats = manifest.get(
                "_raw_kind_stats_round28") or {}
            for ek, entries in by_kind.items():
                loaded = kinds.get(ek) or []
                # Round-28 D28-P2-4 (`round28_aggregate_mirror`):
                # files[] declarations describe raw rows;
                # loaded aggregate rows are merged form.
                _stats = _raw_stats.get(ek) or {}
                _raw_count = _stats.get("count", len(loaded))
                _raw_min = _stats.get("min_id")
                _raw_max = _stats.get("max_id")
                if _raw_min is None and _raw_max is None:
                    ids = [r.get("id") for r in loaded
                           if isinstance(r, dict)
                           and _is_int_round22(r.get("id"))]
                    _raw_min = min(ids) if ids else None
                    _raw_max = max(ids) if ids else None
                decl_rows = [e.get("rows") for e in entries]
                if all(_is_nonneg_int_round22(x) for x in decl_rows) \
                        and sum(decl_rows) != _raw_count:
                    self.record(
                        f"manifest.{ek}.coverage", "fail",
                        f"files[] rows sum={sum(decl_rows)} "
                        f"raw rows={_raw_count}")
                decl_min = [e.get("min_id") for e in entries
                            if _is_int_round22(e.get("min_id"))]
                decl_max = [e.get("max_id") for e in entries
                            if _is_int_round22(e.get("max_id"))]
                if _raw_min is not None and decl_min and \
                        min(decl_min) != _raw_min:
                    self.record(
                        f"manifest.{ek}.coverage", "fail",
                        f"files[] min_id={min(decl_min)} "
                        f"raw min id={_raw_min}")
                if _raw_max is not None and decl_max and \
                        max(decl_max) != _raw_max:
                    self.record(
                        f"manifest.{ek}.coverage", "fail",
                        f"files[] max_id={max(decl_max)} "
                        f"raw max id={_raw_max}")
        for kind, meta in kinds_meta.items():
            if not isinstance(meta, dict):
                self.record(f"manifest.{kind}", "fail",
                            "manifest kind entry is not a "
                            "JSON object")
                continue
            meta_files = meta.get("files") or []
            if not isinstance(meta_files, list):
                self.record(f"manifest.{kind}.files", "fail",
                            "manifest kind files is not a list")
                meta_files = []
            for fname in meta_files:
                if fname in top_by_path:
                    continue  # already verified above
                if fname == "bundle.json":
                    # Exporter shape: bundle.json's hash is the top-level
                    # `bundle_json_sha256`, verified once below — not
                    # per kind. Step 4 shape: small kinds claim
                    # bundle.json's hash on the per-kind entry; verify
                    # the file once per kind (same hash, same file --
                    # cheap via the cache). A missing hash fails (R-M6).
                    if shape == "exporter-v2":
                        # Round-26 D26-P2-4: a per-kind sha
                        # claim is still a bundle.json claim
                        # the importer verifies; a wrong one
                        # must fail here, not at import.
                        if meta.get("sha256") is not None:
                            verify_file(kind, fname,
                                        meta.get("sha256"))
                        continue
                    verify_file(kind, fname, meta.get("sha256"))
                    continue
                verify_file(kind, fname, meta.get("sha256"))
            # Small kinds: rows_in_bundle_json must match.
            # Round-26 D26-P2-5: semantics are RAW bundle.json
            # rows (exporter/importer count), not the
            # normalized loaded rows (settings dedupe /
            # protected-skip made the two disagree).
            if kinds is not None and meta.get("rows_in_bundle_json") is not None:
                loaded = kinds.get(kind)
                want_rows = meta["rows_in_bundle_json"]
                raw_counts = manifest.get(
                    "_raw_bundle_json_counts_round26") or {}
                if kind in raw_counts:
                    got_rows = raw_counts[kind]
                else:
                    got_rows = len(loaded) \
                        if loaded is not None else None
                self.record(
                    f"{kind}.counts.rows_in_bundle_json",
                    "pass" if got_rows == want_rows else "fail",
                    f"manifest={want_rows} bundle_rows={got_rows}")
        # R-M6: bundle.json itself must be hash-covered in the exporter
        # shape — it is not listed in `files[]`, so its SHA-256 lives in
        # the top-level `bundle_json_sha256`. A manifest without it fails
        # the gate (missing hash = fail, never skip).
        if shape == "exporter-v2":
            want_bundle_sha = manifest.get("bundle_json_sha256")
            bjson_path = bundle_path / "bundle.json"
            if not want_bundle_sha:
                self.record("manifest.bundle_json.sha256", "fail",
                            "manifest declares no bundle_json_sha256 for "
                            "bundle.json (hash verification is mandatory)")
            elif not bjson_path.is_file():
                self.record("manifest.bundle_json.sha256", "fail",
                            "bundle.json missing from bundle directory")
            else:
                got = sha256_file(bjson_path)
                self.record(
                    "manifest.bundle_json.sha256",
                    "pass" if got == want_bundle_sha.lower() else "fail",
                    "file=bundle.json" if got == want_bundle_sha.lower() else
                    f"sha256 mismatch: got {got[:16]}...")
        # Quarantine: every listed file exists and matches its hash, and
        # the total line count matches the declared count. Quarantined
        # rows are NOT in any kind count.
        q = manifest.get("quarantine") or {}
        if not isinstance(q, dict):
            self.record("manifest.quarantine", "fail",
                        "manifest quarantine is not a JSON object")
            q = {}
        q_files = q.get("files") or []
        if not isinstance(q_files, list) or not all(
                isinstance(f, str) for f in q_files):
            self.record("manifest.quarantine.files", "fail",
                        "manifest quarantine files must be a "
                        "list of strings")
            q_files = [f for f in q_files if isinstance(f, str)] \
                if isinstance(q_files, list) else []
        q_count = q.get("count", 0)
        if not _is_nonneg_int_round22(q_count):
            # Round-22: negative / non-integer quarantine
            # count must fail loudly, never silently skip.
            self.record("manifest.quarantine.count", "fail",
                        f"declared quarantine count={q_count!r} "
                        "is not a non-negative integer")
            q_count = 0
        if q_files or q_count > 0:
            total_lines = 0
            for fname in q_files:
                # Files already covered by the top-level files[] loop
                # above were verified there (same check name); only
                # verify here when the manifest lists the file solely
                # under quarantine (Step 4 shape).
                if fname not in top_by_path:
                    verify_file("quarantine", fname, q.get("sha256"))
                qpath = bundle_path / fname
                if _is_file_round22(qpath):
                    try:
                        with qpath.open(encoding="utf-8") as fh:
                            total_lines += sum(
                                1 for line in fh if line.strip())
                    except (UnicodeDecodeError, OSError) as exc:
                        self.record(
                            "manifest.quarantine.count", "fail",
                            f"quarantine file {fname} is not "
                            f"valid UTF-8: {exc}")
            self.record(
                "manifest.quarantine.count",
                "pass" if total_lines == q_count else "fail",
                f"declared={q_count} files_hold={total_lines}")
            # Round-28 D28-P2-6 (`round28_quarantine_reconcile`)
            _q_reasons = q.get("reasons") or {}
            _q_actual = manifest.get(
                "_quarantine_actual_round28")
            if isinstance(_q_reasons, dict) and q.get(
                    "_reasons_declared_round28"):
                _reasons_ok = (
                    sum(v for v in _q_reasons.values()
                        if _is_nonneg_int_round22(v)) == q_count
                    and (_q_actual is None
                         or _q_reasons == _q_actual))
                self.record(
                    "manifest.quarantine.reasons",
                    "pass" if _reasons_ok else "fail",
                    f"reasons={_q_reasons} count={q_count}")
            if not q_files and q_count > 0:
                self.record("manifest.quarantine.sha256", "fail",
                            "quarantine rows declared but no file listed")
        elif isinstance(q.get("file"), str) and q.get("file"):
            qpath = bundle_path / q["file"]
            if _is_file_round22(qpath) and q.get("sha256"):
                got = sha256_file(qpath)
                self.record(
                    "manifest.quarantine.sha256",
                    "pass" if got == q["sha256"].lower() else "fail",
                    f"file={q['file']}" if got == q["sha256"].lower()
                    else f"sha256 mismatch: got {got[:16]}...")
            elif q_count > 0:
                self.record("manifest.quarantine.sha256", "fail",
                            "quarantine file declared but missing")

    def check_tallies(self, manifest):
        """Per-kind tally reconciliation (exporter shape only): on a fresh
        export, source == exported + quarantined + dropped_retention +
        dropped_other + malformed (+ resumed, 0 on a fresh export) +
        merged (rows folded into an aggregated row by the stat_users
        aggregation; 0 for every other kind). On a resumed export the
        cumulative top-level numbers mix two dumps and do NOT reconcile;
        `latest_run` holds the new run's own tallies, which reconcile
        the same way. A mismatch means rows vanished between the dump
        and the bundle."""
        if manifest is None:
            return
        kinds_meta = manifest.get("kinds", {})
        if not isinstance(kinds_meta, dict):
            self.record("tallies", "fail",
                        "manifest kinds is not a JSON object")
            return
        any_tallies = any(isinstance(m, dict)
                          and m.get("tallies") is not None
                          for m in kinds_meta.values())
        if not any_tallies:
            self.record("tallies", "skip",
                        "manifest declares no per-kind tallies "
                        "(Step 4 schema shape); reconciliation not checked")
            return
        resumed = manifest.get("resumed_from") is not None
        for kind in sorted(kinds_meta, key=str):
            meta = kinds_meta[kind]
            if not isinstance(meta, dict):
                self.record(f"{kind}.tallies", "fail",
                            "manifest kind entry is not a "
                            "JSON object")
                continue
            tallies = (meta.get("latest_run") if resumed
                       else meta.get("tallies"))
            if tallies is None:
                # Round-23: resumed bundle without latest_run
                # cannot reconcile -- fail, never skip.
                if resumed and meta.get("tallies") is not None:
                    self.record(
                        f"{kind}.tallies", "fail",
                        "resumed bundle declares no latest_run "
                        "tallies; reconciliation impossible")
                else:
                    self.record(f"{kind}.tallies", "skip",
                                "no tallies for this kind in "
                                "the manifest")
                continue
            if not isinstance(tallies, dict):
                self.record(f"{kind}.tallies", "fail",
                            "manifest tallies is not a JSON object")
                continue
            # Round-22 D22-P2-1
            # (`round22_verify_manifest_shapes`): every tally
            # must be a non-negative integer. Negative values
            # used to cancel out and reconcile as pass.
            bad_tallies = [f for f in TALLY_FIELDS
                           if f in tallies
                           and not _is_nonneg_int_round22(tallies[f])]
            if bad_tallies:
                self.record(
                    f"{kind}.tallies", "fail",
                    "manifest tallies not non-negative "
                    "integer(s): " + ", ".join(
                        f"{f}={tallies[f]!r}" for f in bad_tallies))
                continue
            if tallies.get("_missing"):
                self.record(
                    f"{kind}.tallies", "fail",
                    "manifest tallies missing field(s): "
                    + ", ".join(tallies["_missing"]))
                continue
            total = sum(tallies[f] for f in TALLY_FIELDS
                        if f != "source")
            source = tallies.get("source", 0)
            self.record(
                f"{kind}.tallies",
                "pass" if source == total else "fail",
                f"source={source} exported={tallies['exported']} "
                f"quarantined={tallies['quarantined']} "
                f"dropped_retention={tallies['dropped_retention']} "
                f"dropped_other={tallies['dropped_other']} "
                f"malformed={tallies['malformed']} "
                f"resumed={tallies['resumed']} "
                f"merged={tallies.get('merged', 0)}"
                if source != total else
                f"source={source} reconciles")

    def check_stat_users_aggregation(self, manifest, kinds):
        """stat_users aggregation (user decision 2026-12-10, option (a)):
        the exporter folds retained detail rows into one row per
        (user_id, server_rate_bps, record_type, record_at) group,
        summing u/d exactly. The manifest's
        kinds.stat_users.aggregation records the pre-aggregation
        totals; this check proves the bundle rows carry exactly those
        totals and exactly one row per group. Runs with or without a
        target (bundle-only)."""
        kinds_meta = (manifest or {}).get("kinds", {})
        meta = kinds_meta.get("stat_users") or {} \
            if isinstance(kinds_meta, dict) else {}
        if not isinstance(meta, dict):
            meta = {}
        agg = meta.get("aggregation")
        if not isinstance(agg, dict):
            self.record("stat_users.aggregation", "skip",
                        "manifest declares no stat_users aggregation "
                        "(pre-aggregation bundle); totals not checked")
            return
        rows = kinds.get("stat_users")
        if rows is None:
            self.record("stat_users.aggregation", "fail",
                        "manifest declares aggregation but no stat_users "
                        "rows were loaded")
            return
        # Round-22 (`round22_verify_manifest_shapes`): dirty
        # row values record fail instead of crashing sum /
        # set hashing; group keys are canon_json text.
        def _agg_num(v):
            return v if _is_int_round22(v) else None
        bad_rows = sum(1 for r in rows
                       if not isinstance(r, dict)
                       or (r.get("u") is not None
                           and _agg_num(r.get("u")) is None)
                       or (r.get("d") is not None
                           and _agg_num(r.get("d")) is None))
        if bad_rows:
            self.record("stat_users.aggregation", "fail",
                        f"{bad_rows} stat_users row(s) have "
                        "non-integer u/d")
            return
        total_u = sum((r.get("u") or 0) for r in rows)
        total_d = sum((r.get("d") or 0) for r in rows)
        keys = {canon_json([r.get("user_id"),
                            r.get("server_rate_bps")
                            if r.get("server_rate_bps") is not None
                            else 10_000,
                            r.get("record_type") or "d",
                            r.get("record_at")]) for r in rows}
        _raw_count = meta.get("_raw_count_round28")
        ok = (len(rows) == agg.get("output_rows")
              and (_raw_count is None
                   or _raw_count == agg.get("output_rows"))
              and agg.get("groups", agg.get("output_rows"))
              == agg.get("output_rows")
              and total_u == agg.get("input_u") == agg.get("output_u")
              and total_d == agg.get("input_d") == agg.get("output_d")
              and len(keys) == len(rows))
        self.record(
            "stat_users.aggregation",
            "pass" if ok else "fail",
            f"{len(rows)} rows, {len(keys)} groups, u/d totals "
            f"preserved (u={total_u}, d={total_d})" if ok else
            f"rows={len(rows)} expected={agg.get('output_rows')} "
            f"u={total_u} expected={agg.get('input_u')} "
            f"d={total_d} expected={agg.get('input_d')} "
            f"groups={len(keys)}")

    @staticmethod
    def _exported_at_epoch(manifest):
        """Manifest `exported_at` -> unix epoch. Round-28
        D28-P2-7 (`round28_exported_at_chrono`): same
        parser as load validation, so a load-accepted
        spelling always derives the same epoch."""
        return _parse_exported_at_round28(
            manifest.get("exported_at"))

    def _retention_cutoffs(self, manifest):
        """Round-29 D29-P2-4 (`round29_retention_derived`):
        effective cutoffs = explicit representable verbatim,
        explicit null keep-all, absent/unrepresentable kinds
        derived from exported_at exactly as the importer
        (stat_users 7 days, stat_servers 2 months, audit 3
        months, machine 24h; NO grace). Anchor-missing kinds
        were load-rejected when rows exist, so they simply
        contribute no cutoff here."""
        manifest = manifest or {}
        effective = _effective_retention_cutoffs_round29(
            manifest.get("retention_cutoffs"),
            self._exported_at_epoch(manifest))
        return {k: v for k, v in effective.items()
                if _is_int_round22(v)}

    def check_kind(self, kind, rows, manifest_kind=None, manifest_files=None):
        """Counts + chunk hashes + money for one kind. `rows` is None for
        a manifest kind with no local spec (counts only)."""
        spec = KIND_SPECS.get(kind)
        if spec is None:
            self.record(f"{kind}.counts", "skip",
                        "no kind spec in this verifier version; "
                        "count check needs Step 3 field mapping")
            return
        if rows is None:
            self.record(f"{kind}.counts", "skip",
                        "kind declared in manifest but no bundle rows loaded")
            return
        # Round-22 (`round22_verify_manifest_shapes`):
        # check-stage row shapes -- non-object rows record
        # fail and are excluded, never crash the check.
        if not isinstance(rows, list):
            self.record(f"{kind}.rows", "fail",
                        "bundle rows for this kind are not a list")
            return
        bad_rows = sum(1 for r in rows if not isinstance(r, dict))
        if bad_rows:
            self.record(f"{kind}.rows", "fail",
                        f"{bad_rows} bundle row(s) are not "
                        "JSON objects")
            rows = [r for r in rows if isinstance(r, dict)]
        sorted_rows = bundle_rows_sorted(kind, rows)
        # -- counts --
        if manifest_kind is not None:
            declared = manifest_kind.get("count")
            if declared is not None:
                # Round-28 D28-P2-4: manifest count is raw
                # rows; bundle_rows here is merged form for
                # aggregate kinds.
                _raw_count = manifest_kind.get(
                    "_raw_count_round28", len(rows))
                self.record(
                    f"{kind}.counts.manifest_vs_bundle",
                    "pass" if declared == _raw_count else "fail",
                    f"manifest={declared} raw_rows={_raw_count} "
                    f"bundle_rows={len(rows)}")
        # -- chunk hashes --
        # D-M45: a manifest may EXTEND the hash field set, never shrink
        # it below the built-in spec (a hash over only `id` would pass
        # any content drift).
        if manifest_kind is not None and not isinstance(manifest_kind, dict):
            self.record(f"{kind}.manifest", "fail",
                        "manifest kind entry is not a JSON object")
            manifest_kind = None
        declared_fields = (manifest_kind or {}).get("hash_fields")
        if declared_fields:
            # Round-22 (`round22_verify_manifest_shapes`):
            # element shapes validated; dirty declarations
            # record fail and fall back to the built-in spec.
            def _hash_entry_name(e):
                if isinstance(e, str):
                    return e
                if (isinstance(e, (list, tuple)) and len(e) == 2
                        and isinstance(e[0], str)
                        and isinstance(e[1], str)):
                    return e[0]
                return None
            if (not isinstance(declared_fields, list)
                    or any(_hash_entry_name(e) is None
                           for e in declared_fields)):
                self.record(
                    f"{kind}.hash_fields", "fail",
                    "manifest hash_fields entries must be field "
                    "names or [field, type] string pairs; using "
                    "the built-in spec")
                manifest_kind = dict(manifest_kind, hash_fields=None)
                declared_fields = None
        if declared_fields:
            declared_names = {
                e[0] if isinstance(e, (list, tuple)) else e
                for e in declared_fields}
            builtin_names = {n for n, _c, _t in spec["fields"]}
            missing = builtin_names - declared_names
            if missing:
                self.record(
                    f"{kind}.hash_fields", "fail",
                    "manifest hash_fields omit built-in field(s): "
                    + ", ".join(sorted(missing))
                    + "; using the built-in spec")
                manifest_kind = dict(manifest_kind, hash_fields=None)
        fields = self._fields_for(kind, manifest_kind)
        target_settings = None
        if self.target is not None:
            extra = (kind == "plans" and self._extra_sentinel_plan)
            detail = " import_sentinel=1" if extra else ""
            if kind == "settings":
                # Check metadata in its actual storage types. In
                # particular, JSON decoding must not turn text 'null'
                # into SQL NULL before the generated-row check.
                storage_fields = {n: t for n, _c, t in spec["fields"]}
                if any(n in storage_fields and typ != storage_fields[n]
                       for n, _col, typ in fields):
                    self.record("settings.hash_fields", "fail",
                                "built-in settings fields must use their storage types")
                    fields = [(n, col, storage_fields.get(n, typ))
                              for n, col, typ in fields]
                try:
                    target_settings = self.target.fetch_chunk(
                        spec["table"], fields, spec["id_col"], None, None)
                except TargetError:
                    self.record("settings.counts.target", "fail",
                                "could not read target settings")
                    return
                target_count = len(target_settings)
                target_settings, extra = self._reconcile_settings(
                    sorted_rows, target_settings)
                target_settings = bundle_rows_sorted(kind, target_settings)
                detail = " generated_secure_path=1" if extra else ""
            else:
                try:
                    target_count = self.target.count(spec["table"])
                except TargetError as exc:
                    self.record(f"{kind}.counts.target", "fail", str(exc))
                    return
            self.record(
                f"{kind}.counts.bundle_vs_target",
                "pass" if target_count == len(rows) + extra else "fail",
                f"bundle_rows={len(rows)} target={target_count}{detail}")
        if spec["id_col"] != "name":
            n_bad_id = sum(1 for r in rows
                           if r.get("id") is not None
                           and not _is_int_round22(r.get("id")))
            if n_bad_id:
                self.record(
                    f"{kind}.ids", "fail",
                    f"{n_bad_id} bundle row(s) have non-integer "
                    "id; chunk ranges cannot cover them")
        if spec["id_col"] != "name" and kind != "users":
            n_no_id = sum(1 for r in rows if r.get("id") is None)
            if n_no_id:
                self.record(
                    f"{kind}.ids", "fail",
                    f"{n_no_id} bundle row(s) have no id; chunk ranges "
                    "cannot cover them")
        if kind == "users" and any(r.get("id") is None for r in rows):
            n = sum(1 for r in rows if r.get("id") is None)
            self.record(
                f"{kind}.hash", "skip",
                f"{n} bundle user(s) have no legacy id (fresh sequence "
                "ids); per-row hash comparison requires preserved ids -- "
                "counts and money still checked")
        else:
            # Round-22 (`round22_verify_manifest_shapes`):
            # chunk declaration shapes recorded as fail when
            # dirty (defs themselves are sanitized).
            raw_chunks = (manifest_kind or {}).get("chunk_hashes")
            if raw_chunks is not None and (
                    not isinstance(raw_chunks, list)
                    or any(not isinstance(c, dict)
                           or not (c.get("first_id") is None
                                   or _is_int_round22(c.get("first_id")))
                           or not (c.get("last_id") is None
                                   or _is_int_round22(c.get("last_id")))
                           or not (c.get("sha256") is None
                                   or isinstance(c.get("sha256"), str))
                           for c in raw_chunks
                           if isinstance(raw_chunks, list))):
                self.record(
                    f"{kind}.hash.chunk_hashes", "fail",
                    "manifest chunk_hashes entries must be "
                    "objects with integer first_id/last_id and "
                    "string sha256")
            if manifest_files is not None and (
                    not isinstance(manifest_files, list)
                    or any(not isinstance(f, dict)
                           for f in manifest_files
                           if isinstance(manifest_files, list))):
                self.record(
                    f"{kind}.hash.manifest_files", "fail",
                    "manifest files[] entries must be JSON objects")
            chunk_defs = self._chunk_defs(
                kind, sorted_rows, manifest_kind, manifest_files)
            ranges = sorted(
                (f, l) for f, l, _w, _n in chunk_defs
                if f is not None and l is not None)
            for (f1, l1), (f2, _l2) in zip(ranges, ranges[1:]):
                if f2 <= l1:
                    self.record(
                        f"{kind}.hash.chunk_ranges", "fail",
                        f"overlapping chunk ranges {f1}..{l1} and "
                        f"starting at {f2}; target rows would be "
                        "counted twice")
                    break
            # Round-23 (`round23_verify_coverage`): chunk
            # ranges must cover every int-id row and declared
            # per-chunk rows must match (narrowed ranges were
            # a silent false-green).
            if spec["id_col"] != "name" and chunk_defs and \
                    any(f is not None for f, _l, _w, _n in chunk_defs):
                covered = set()
                for f0, l0, _w0, n0 in chunk_defs:
                    if f0 is None or l0 is None:
                        continue
                    in_range = self._rows_in_range(
                        kind, sorted_rows, f0, l0)
                    covered.update(id(r) for r in in_range)
                    if _is_nonneg_int_round22(n0) \
                            and n0 != len(in_range):
                        self.record(
                            f"{kind}.hash.chunk_coverage", "fail",
                            f"chunk {f0}..{l0} declares rows={n0} "
                            f"but holds {len(in_range)}")
                uncovered = [r for r in sorted_rows
                             if _is_int_round22(r.get("id"))
                             and id(r) not in covered]
                if uncovered:
                    self.record(
                        f"{kind}.hash.chunk_coverage", "fail",
                        f"{len(uncovered)} int-id row(s) outside "
                        "every declared chunk range")
            for first_id, last_id, want, _n in chunk_defs:
                chunk_rows = self._rows_in_range(
                    kind, sorted_rows, first_id, last_id)
                bundle_hash = chunk_hash(chunk_rows, fields)
                label = (f"chunk {first_id}..{last_id}" if first_id is not None
                         else "chunk all")
                if want is not None:
                    self.record(
                        f"{kind}.hash.bundle_vs_manifest.{label}",
                        "pass" if bundle_hash == want else "fail",
                        f"manifest={want[:16]}... computed={bundle_hash[:16]}..."
                        if kind != "settings" and bundle_hash != want else "")
                if self.target is not None:
                    try:
                        target_rows = target_settings
                        if target_rows is None:
                            target_rows = self.target.fetch_chunk(
                                spec["table"], fields, spec["id_col"],
                                first_id, last_id)
                    except TargetError as exc:
                        self.record(f"{kind}.hash.target.{label}", "fail",
                                    str(exc))
                        continue
                    try:
                        target_rows = self._adjust_target_rows(
                            kind, chunk_rows, target_rows)
                    except TargetError as exc:
                        self.record(
                            f"{kind}.hash.target.{label}", "fail",
                            str(exc))
                        continue
                    target_hash = chunk_hash(target_rows, fields)
                    matched = target_hash == bundle_hash
                    if matched:
                        detail = f"{len(chunk_rows)} rows"
                    else:
                        detail = (f"{len(chunk_rows)} bundle rows, "
                                  f"{len(target_rows)} target rows")
                        if kind != "settings":
                            detail = (f"bundle={bundle_hash[:16]}... "
                                      f"target={target_hash[:16]}... ({detail})")
                    self.record(
                        f"{kind}.hash.bundle_vs_target.{label}",
                        "pass" if matched else "fail", detail)
        # -- money --
        if kind == "settings":
            # A legacy manifest can extend the money column list for
            # other kinds. Settings have no money fields, and a parse
            # error could expose a setting value in the report.
            meta = manifest_kind or {}
            if meta.get("money_columns") not in (None, []):
                self.record("settings.money_columns", "fail",
                            "settings do not have money columns")
            if meta.get("source_money") or meta.get("source_money_unparseable"):
                self.record("settings.money.source", "fail",
                            "settings do not have source money totals")
            return
        money_cols = list(spec["money"])
        if manifest_kind is not None and manifest_kind.get("money_columns"):
            raw_money = manifest_kind["money_columns"]
            if (not isinstance(raw_money, list)
                    or not all(isinstance(f, str) for f in raw_money)):
                self.record(
                    f"{kind}.money_columns", "fail",
                    "manifest money_columns must be a list of "
                    "column names; checking the built-in set")
                raw_money = []
            declared_money = list(raw_money)
            builtin_money = {f for f, _l in spec["money"]}
            missing_money = builtin_money - set(declared_money)
            if missing_money:
                # D-M45: same superset rule as hash_fields.
                self.record(
                    f"{kind}.money_columns", "fail",
                    "manifest money_columns omit built-in column(s): "
                    + ", ".join(sorted(missing_money))
                    + "; checking the built-in set plus declared extras")
            money_cols += [(f, f) for f in declared_money
                           if f not in builtin_money]
        # Source-side money check (blocker-1): when the manifest
        # declares source sums (currently plan prices, integer cents),
        # the bundle sum must match them — otherwise a lost price would
        # pass vacuously as bundle 0 == target 0. Runs with and without
        # a target; an unparseable source value fails loudly too.
        source_money = ((manifest_kind or {}).get("source_money") or {})
        if not isinstance(source_money, dict):
            self.record(f"{kind}.money.source", "fail",
                        "manifest source_money is not a JSON "
                        "object; source sums not checked")
            source_money = {}
        if (manifest_kind or {}).get("source_money_unparseable"):
            self.record(f"{kind}.money.source_unparseable", "fail",
                        f"{manifest_kind['source_money_unparseable']} "
                        "source money value(s) could not be parsed "
                        "(see manifest source_money_unparseable)")
        for field, _label in money_cols:
            try:
                b_sum = bundle_money_sum(kind, rows, field)
            except ValueError as exc:
                self.record(f"{kind}.money.{field}", "fail", str(exc))
                continue
            if field in source_money:
                src = source_money[field]
                self.record(f"{kind}.money.{field}.source",
                            "pass" if b_sum == src else "fail",
                            f"bundle={b_sum} source={src} (cents)"
                            if b_sum != src else f"{b_sum} cents")
            if self.target is None:
                if field not in source_money:
                    self.record(f"{kind}.money.{field}", "skip",
                                f"bundle sum={b_sum} (no target to compare)")
                continue
            try:
                t_sum = self.target.sum_money(spec["table"], field)
            except TargetError as exc:
                self.record(f"{kind}.money.{field}", "fail", str(exc))
                continue
            self.record(
                f"{kind}.money.{field}",
                "pass" if b_sum == t_sum else "fail",
                f"bundle={b_sum} target={t_sum} (cents)"
                if b_sum != t_sum else f"{b_sum} cents")

    def _target_coupon_finite(self, coupon_id):
        try:
            if not self.target.table_exists("v2_coupon"):
                return False
            return self.target.scalar(
                "SELECT COUNT(*) FROM v2_coupon WHERE id = "
                f"{int(coupon_id)} AND limit_use IS NOT NULL") > 0
        except Exception:
            return False

    @staticmethod
    def _reconcile_settings(bundle_rows, target_rows):
        """Remove only the one additional row created by app bootstrap."""
        source_names = [r.get("name") for r in bundle_rows]
        target_names = [r.get("name") for r in target_rows]
        if any(not isinstance(n, str) for n in source_names + target_names):
            return target_rows, False
        source_keys = set(source_names)
        if source_keys & ADMIN_PATH_KEYS or len(source_keys) != len(bundle_rows):
            return target_rows, False
        target_by_key = dict(zip(target_names, target_rows))
        if (len(target_by_key) != len(target_rows)
                or target_by_key.keys() != source_keys | {"secure_path"}):
            return target_rows, False
        candidate = target_by_key["secure_path"]
        value = candidate.get("value")
        if (not isinstance(value, str) or not GENERATED_SECURE_PATH.fullmatch(value)
                or any(k not in candidate or candidate[k] is not None
                       for k in ("group", "type"))):
            return target_rows, False
        return [r for r in target_rows if r["name"] != "secure_path"], True

    def _adjust_target_rows(self, kind, bundle_rows, target_rows):
        """Apply the importer's documented behaviours so the comparison
        tests the importer, not the spec: (a) a bundle row with no
        created_at/updated_at gets NOW() on import -- blank both sides;
        (b) a dangling machine/parent/invite reference is NULLed on
        import -- if the referenced row does not exist in the target,
        treat the target NULL as equal to the bundle value."""
        by_id = {}
        for r in bundle_rows:
            if not isinstance(r, dict):
                continue
            key = r.get("name") if KIND_SPECS[kind]["id_col"] == "name" else r.get("id")
            if key is not None:
                by_id[canon_json(key)] = r
        out = []
        for t in target_rows:
            if not isinstance(t, dict):
                out.append(t)
                continue
            if (kind == "plans" and self._extra_sentinel_plan
                    and t.get("id") == SENTINEL_PLAN_ID):
                continue
            key = t.get("name") if KIND_SPECS[kind]["id_col"] == "name" else t.get("id")
            key = canon_json(key) if key is not None else None
            b = by_id.get(key)
            if b is None:
                out.append(t)
                continue
            t = dict(t)
            for col in ("created_at", "updated_at"):
                if b.get(col) is None:
                    t[col] = None
            if kind == "payments" and not b.get("uuid"):
                t["uuid"] = b.get("uuid")
            if kind == "coupons":
                # D11-P2-2: null window ends import as NOW().
                for col in ("started_at", "ended_at"):
                    if b.get(col) is None:
                        t[col] = None
            for col, parent_table in DANGLING_OK.get(kind, []):
                if (b.get(col) is not None and t.get(col) is None
                        and not self.target.row_exists(parent_table, b[col])):
                    t[col] = b[col]
            # Round-27 D27-P2-3: coupon/callback probe
            # rewrite against a TARGET-resident owner (the
            # bundle-internal case is mirrored at load).
            # Accept exactly the probe candidate shape.
            if kind == "coupons":
                _bc, _tc = b.get("code"), t.get("code")
                if isinstance(_bc, str) and isinstance(
                        _tc, str) and _tc != _bc and \
                        _is_int_round22(b.get("id")) and \
                        _tc == _probe_round27(
                            _bc, b["id"], 64, {_bc: -1}):
                    t["code"] = _bc
            if kind == "orders":
                _bc, _tc = b.get("callback_no"), t.get(
                    "callback_no")
                if isinstance(_bc, str) and _bc and \
                        isinstance(_tc, str) and _tc != _bc \
                        and _is_int_round22(b.get("id")) and \
                        not _is_manual_callback(_bc) and \
                        _tc == _probe_round27(
                            _bc, b["id"], 255, {_bc: -1}):
                    t["callback_no"] = _bc
            if kind == "orders":
                original_plan = self._orphan_plan_ids.get(b.get("id"))
                if (original_plan is not None and b.get("plan_id") == original_plan
                        and t.get("plan_id") == SENTINEL_PLAN_ID):
                    t["plan_id"] = original_plan
                # (c) a manual-settlement callback_no
                # (`manual_operation` / `manual_operation-dup-<id>`)
                # is stored as manual_paid=TRUE and callback_no=NULL on
                # import -- treat the target NULL as equal to the bundle
                # marker (blocker-5).
                cb = b.get("callback_no")
                if cb is not None and t.get("callback_no") is None \
                        and _is_manual_callback(cb):
                    t["callback_no"] = cb
                # Round-17 D17-P2-3
                # (`round17_coupon_marker_target`): the importer
                # reads finite-limit coupons from the TARGET
                # table (merge/re-import may hold a finite
                # coupon the bundle does not carry), while the
                # bundle-side expectation only knows bundle
                # coupons. When the target coupon is finite and
                # the status qualifies, the importer's TRUE is
                # correct -- treat it as equal to the bundle
                # expectation instead of false-red.
                if (b.get("coupon_limit_deducted") is False
                        and t.get("coupon_limit_deducted") is True
                        and b.get("status") in (0, 1, 3, 4)
                        and b.get("coupon_id") is not None
                        and self._target_coupon_finite(b["coupon_id"])):
                    t["coupon_limit_deducted"] = False
            out.append(t)
        return out

    def check_sequences(self, kinds_present):
        if self.target is None:
            return
        if self.target.kind != "postgres":
            self.record("sequences", "skip",
                        "sequence state is Postgres-only; the SQLite "
                        "stand-in cannot verify it (UNVERIFIED)")
            return
        for kind in kinds_present:
            spec = KIND_SPECS.get(kind)
            if not spec or not spec.get("sequence"):
                continue
            try:
                ok, info = self.target.sequence_ok(spec["table"], spec["sequence"])
            except TargetError as exc:
                self.record(f"sequence.{kind}", "fail", str(exc))
                continue
            self.record(f"sequence.{kind}",
                        "pass" if ok else "fail", str(info))

    def check_fk_integrity(self, kinds_present):
        if self.target is None:
            return
        tables = {KIND_SPECS[k]["table"] for k in kinds_present
                  if k in KIND_SPECS}
        for child, col, parent in FK_CHECKS:
            if child not in tables or parent not in tables:
                continue
            try:
                n = self.target.fk_violations(child, col, parent)
            except TargetError as exc:
                self.record(f"fk.{child}.{col}", "fail", str(exc))
                continue
            self.record(f"fk.{child}.{col}",
                        "pass" if n == 0 else "fail",
                        f"{n} dangling reference(s)" if n else "")
        for child, col, parent in FK_CHECKS_WARN:
            if child not in tables or parent not in tables:
                continue
            try:
                n = self.target.fk_violations(child, col, parent)
            except TargetError as exc:
                self.record(f"fk.{child}.{col}", "fail", str(exc))
                continue
            # Preserved-dangling by design (D-M43): report, never fail.
            self.record(f"fk.{child}.{col}", "pass",
                        f"{n} dangling reference(s) preserved by design"
                        if n else "")

    def check_new_state_tables(self):
        """Batch-3/5 state tables (D-M42): no bundle rows exist for
        these, so verify target-side integrity instead -- FK orphans,
        negative money, attempt expiry presence. A missing table
        (pre-migration target / sqlite stand-in) skips explicitly."""
        if self.target is None:
            return
        checks = [
            ("v2_order_open_snapshot", "orphans",
             "SELECT COUNT(*) FROM v2_order_open_snapshot s "
             "LEFT JOIN v2_order o ON o.id = s.order_id "
             "LEFT JOIN v2_user u ON u.id = s.user_id "
             "WHERE o.id IS NULL OR u.id IS NULL"),
            ("v2_order_clawback", "orphans_or_negative",
             "SELECT COUNT(*) FROM v2_order_clawback c "
             "LEFT JOIN v2_order o ON o.id = c.order_id "
             "WHERE o.id IS NULL OR COALESCE(c.refund_amount, 0) < 0 "
             "OR c.commission_clawed < 0 OR c.balance_clawed < 0"),
            ("v2_payment_reconciliation", "negative_refund",
             "SELECT COUNT(*) FROM v2_payment_reconciliation "
             "WHERE COALESCE(refund_amount, 0) < 0"),
            ("v2_order_payment_attempt", "null_expiry",
             "SELECT COUNT(*) FROM v2_order_payment_attempt "
             "WHERE expires_at IS NULL"),
            ("v2_cron_daily_run", "negative_attempts",
             "SELECT COUNT(*) FROM v2_cron_daily_run WHERE attempts < 0"),
            ("v2_user", "negative_debt_or_remainder",
             "SELECT COUNT(*) FROM v2_user WHERE balance_debt < 0 "
             "OR commission_debt < 0 OR traffic_remainder_u < 0 "
             "OR traffic_remainder_u >= 10000 "
             "OR traffic_remainder_d < 0 "
             "OR traffic_remainder_d >= 10000"),
        ]
        for table, label, sql in checks:
            name = f"state.{table}.{label}"
            try:
                if not self.target.table_exists(table):
                    self.record(name, "skip",
                                f"{table} absent in target")
                    continue
                if table == "v2_user" and not self.target.column_exists(
                        "v2_user", "balance_debt"):
                    self.record(name, "skip",
                                "debt columns absent in target")
                    continue
                n = self.target.scalar(sql)
            except TargetError as exc:
                self.record(name, "fail", str(exc))
                continue
            self.record(name, "pass" if n == 0 else "fail",
                        f"{n} violating row(s)" if n else "")

    def check_sentinel(self, manifest, kinds=None):
        # Round-24: target errors are a fail record, never a
        # traceback with no report.
        self._orphan_plan_ids = {}
        self._extra_sentinel_plan = False
        try:
            self._check_sentinel_inner(manifest, kinds)
        except TargetError as exc:
            self.record("sentinel", "fail", str(exc))

    def _check_sentinel_inner(self, manifest, kinds):
        """Orphan-plan sentinel. The sentinel id is the fixed contract
        constant 0 ("已删除套餐") -- the exporter never declares it, the
        importer creates it only when orphan orders exist. The declaration
        part runs without a target (a manifest declaring any other id
        fails loudly even in --bundle-only mode); the target part needs
        one. Orphan orders come from the normalized
        `orphans.orders_missing_plan` (either manifest spelling)."""
        if manifest is None:
            self.record("sentinel", "skip", "no manifest")
            return
        declared = manifest.get("sentinel_plan")
        # Round-22 (`round22_verify_manifest_shapes`).
        if declared is not None and not isinstance(declared, dict):
            self.record("sentinel.plan", "fail",
                        "manifest sentinel_plan is not a JSON object")
            return
        orphans_raw = manifest.get("orphans") or {}
        orphans = orphans_raw.get("orders_missing_plan", []) \
            if isinstance(orphans_raw, dict) else []
        if not isinstance(orphans, list):
            self.record("sentinel.orphans", "fail",
                        "manifest orphans list is not a list")
            return
        if declared is not None:
            sid = declared.get("id")
            valid_id = _is_int_round22(sid) and sid == SENTINEL_PLAN_ID
            self.record("sentinel.plan.id",
                        "pass" if valid_id else "fail",
                        f"manifest declares sentinel_plan id={sid}; "
                        f"contract is id={SENTINEL_PLAN_ID}"
                        if not valid_id else f"id={sid}")
            name = declared.get("name")
            if name is not None:
                self.record(
                    "sentinel.plan.name",
                    "pass" if name == SENTINEL_PLAN_NAME else "fail",
                    f"manifest declares sentinel_plan name={name!r}; "
                    f"contract is {SENTINEL_PLAN_NAME!r}"
                    if name != SENTINEL_PLAN_NAME else f"name={name!r}")
            if not valid_id:
                # A wrong declared id is a contract violation, not a
                # target problem: fail here and stop -- no target row
                # under the declared id can satisfy the gate.
                self.record("sentinel.plan.exists", "fail",
                            f"declared sentinel id={sid} is not the "
                            f"contract id={SENTINEL_PLAN_ID}")
                return
            if name is not None and name != SENTINEL_PLAN_NAME:
                return
        else:
            sid = SENTINEL_PLAN_ID
        if kinds is None and orphans:
            self.record("sentinel.orphans.source", "fail",
                        "cannot verify orphan declarations without the bundle rows")
            return
        plans = {r["id"] for r in (kinds or {}).get("plans", [])
                 if isinstance(r, dict) and _is_int_round22(r.get("id"))}
        bundle_has_sentinel = sid in plans
        # Older bundles can carry both the placeholder and the already
        # remapped order. Verify them as ordinary bundle rows, with no
        # count allowance or order projection.
        source_orphans = {}
        for row in (kinds or {}).get("orders", []):
            if not isinstance(row, dict):
                continue
            oid, pid = row.get("id"), row.get("plan_id")
            if (_is_int_round22(oid) and _is_int_round22(pid)
                    and (pid == sid or pid not in plans)):
                source_orphans[oid] = pid
        declared_orphans = {}
        for entry in orphans:
            if not isinstance(entry, dict):
                self.record("sentinel.orphan.entry", "fail",
                            "manifest orphan entry is not an object")
                return
            oid, missing_plan = entry.get("order_id"), entry.get("missing_plan_id")
            if not _is_int_round22(oid) or not _is_int_round22(missing_plan):
                self.record("sentinel.orphan.entry", "fail",
                            "manifest orphan entry needs integer order and original plan ids")
                return
            if oid in declared_orphans:
                self.record("sentinel.orphan.entry", "fail",
                            f"duplicate orphan declaration for order id={oid}")
                return
            if (oid not in source_orphans
                    or (missing_plan in plans and missing_plan != sid)
                    or (missing_plan != source_orphans[oid]
                        and not (bundle_has_sentinel and source_orphans[oid] == sid))):
                self.record("sentinel.orphans.source", "fail",
                            f"orphan declaration for order id={oid} does not match the bundle")
                return
            declared_orphans[oid] = missing_plan
        # Current exporter bundles enumerate every source orphan.
        # Older partial bundles may refer to preexisting target plans.
        # Target counts and hashes still catch undeclared remappings.
        if (manifest.get("shape") == "exporter-v2"
                and declared_orphans.keys() != source_orphans.keys()):
            self.record("sentinel.orphans.source", "fail",
                        f"{len(source_orphans.keys() - declared_orphans.keys())} "
                        "bundle order(s) lack an orphan declaration")
            return
        if self.target is None:
            if not orphans and declared is None:
                self.record("sentinel", "skip",
                            "manifest declares no sentinel plan / orphan "
                            "orders, and no target to check")
            else:
                self.record("sentinel", "skip",
                            "target checks need a target (--bundle-only "
                            "mode); declaration checked above")
            return
        if not orphans and declared is None:
            self.record("sentinel", "skip",
                        "manifest declares no sentinel plan / orphan orders")
            return
        # For a legacy bundle with an already-remapped order, the
        # supplied plan and order still take the ordinary hash path.
        project_orders = {oid: original for oid, original in declared_orphans.items()
                          if source_orphans[oid] != sid}
        check_generated_plan = not bundle_has_sentinel or bool(project_orders)
        if not check_generated_plan:
            row = self.target.plan_row(sid)
        else:
            # Read the same fields as the actual INSERT, including NULLs
            # and JSON containers. Merely hiding a business plan does not
            # turn it into an import placeholder.
            spec = KIND_SPECS["plans"]
            # Compare these timestamps with full precision. The rest
            # of the report uses the bundle's whole-second format.
            fields = [(n, c, "str" if typ == "ts" else typ)
                      for n, c, typ in spec["fields"]]
            rows = self.target.fetch_chunk(spec["table"], fields,
                                           spec["id_col"], sid, sid)
            if len(rows) > 1:
                self.record("sentinel.plan.exists", "fail",
                            "more than one target row has the sentinel id")
                return
            row = rows[0] if rows else None
        if row is None:
            self.record("sentinel.plan.exists", "fail",
                        f"sentinel plan id={sid} not found in v2_plan")
            return
        self.record("sentinel.plan.exists", "pass", f"id={sid}")
        not_sellable = row["show"] is False and row["sell"] is False
        self.record("sentinel.plan.not_sellable",
                    "pass" if not_sellable else "fail",
                    f"show={row['show']} sell={row['sell']} "
                    "(both must be false)")
        if not not_sellable:
            return
        if check_generated_plan:
            mismatches = [field for field, expected in SENTINEL_PLAN_FIELDS.items()
                          if row[field] != expected]
            if (row["created_at"] in (None, "infinity", "-infinity")
                    or row["created_at"] != row["updated_at"]):
                mismatches.append("created_at/updated_at")
            self.record("sentinel.plan.import_fields",
                        "fail" if mismatches else "pass",
                        ("unexpected fields: " + ", ".join(mismatches)
                         if mismatches else "matches the generated placeholder"))
            if mismatches:
                return
        bad = []
        present_original_plans = set()
        for oid, missing_plan in declared_orphans.items():
            got = self.target.order_plan(oid)
            if got != sid:
                bad.append(oid)
        for missing_plan in set(declared_orphans.values()) - {sid}:
            if self.target.row_exists("v2_plan", missing_plan):
                present_original_plans.add(missing_plan)
        if present_original_plans:
            for oid, missing_plan in declared_orphans.items():
                if missing_plan not in present_original_plans:
                    continue
                self.record(f"sentinel.orphan.{oid}.old_plan", "fail",
                            f"old plan id={missing_plan} still exists in "
                            "v2_plan -- this order was not a genuine orphan")
        self.record("sentinel.orders_remapped",
                    "pass" if not bad else "fail",
                    f"{len(orphans)} listed, {len(bad)} not pointing at "
                    f"the sentinel" + (f" (order ids: {bad[:10]})" if bad else ""))
        n = self.target.orders_with_plan(sid)
        self.record("sentinel.orders_count",
                    "pass" if n == len(orphans) else "fail",
                    f"orders pointing at sentinel={n}, "
                    f"manifest lists={len(orphans)}")
        if orphans and not bad and not present_original_plans and n == len(orphans):
            self._orphan_plan_ids = project_orders
            self._extra_sentinel_plan = not bundle_has_sentinel

    def check_hidden_plans(self, manifest, kinds=None):
        try:
            self._check_hidden_plans_inner(manifest, kinds)
        except TargetError as exc:
            self.record("hidden_plans", "fail", str(exc))

    def _check_hidden_plans_inner(self, manifest, kinds=None):
        """Hidden plans still exist and are hidden. The exporter emits no
        `hidden_plans` list, so the set is derived from the bundle itself:
        every plan with `show = false` in the bundle (a hidden plan is
        never dropped and never un-hidden). A Step 4-era manifest may
        additionally list plans; the union is checked."""
        if self.target is None or manifest is None:
            self.record("hidden_plans", "skip",
                        "needs a manifest and a target")
            return
        hidden_ids = {}
        # Round-22 (`round22_verify_manifest_shapes`).
        hidden_raw = manifest.get("hidden_plans") or []
        if not isinstance(hidden_raw, list):
            self.record("hidden_plans", "fail",
                        "manifest hidden_plans is not a list")
            hidden_raw = []
        for entry in hidden_raw:
            pid = entry.get("id") if isinstance(entry, dict) else None
            if _is_int_round22(pid):
                hidden_ids[pid] = "manifest"
            elif pid is not None or not isinstance(entry, dict):
                self.record("hidden_plans.entry", "fail",
                            "manifest hidden_plans entry has no "
                            "integer id")
        if kinds is not None:
            for plan in kinds.get("plans") or []:
                if (isinstance(plan, dict)
                        and plan.get("show") is False
                        and _is_int_round22(plan.get("id"))):
                    hidden_ids.setdefault(plan["id"], "bundle")
        if not hidden_ids:
            self.record("hidden_plans", "skip",
                        "no hidden plans in the manifest or the bundle")
            return
        hidden = [{"id": pid} for pid in sorted(hidden_ids)]
        missing, visible = [], []
        for entry in hidden:
            pid = entry.get("id")
            row = self.target.plan_row(pid)
            if row is None:
                missing.append(pid)
            elif row["show"] is not False:
                visible.append(pid)
        self.record("hidden_plans.exist",
                    "pass" if not missing else "fail",
                    f"{len(hidden)} listed, {len(missing)} missing "
                    f"(ids: {missing[:10]})" if missing else
                    f"all {len(hidden)} present")
        self.record("hidden_plans.hidden",
                    "pass" if not visible else "fail",
                    f"{len(visible)} listed plan(s) still visible "
                    f"(show=true, ids: {visible[:10]})" if visible else
                    "all listed plans have show=false")

    def check_dropped(self, manifest):
        """Dropped kinds. The exporter records them as `skipped_tables`
        (v2_plugins: user decision, drop entirely) and `dropped_tables`
        (v2_log: no PG table); a Step 4-era manifest records a `dropped`
        list instead. Either spelling is normalized to the same entries:
        kind, source_count, reason, target_expected_count (default 0)."""
        if self.target is None or manifest is None:
            self.record("dropped", "skip", "needs a manifest and a target")
            return
        dropped = manifest.get("dropped") or []
        # Round-22 (`round22_verify_manifest_shapes`).
        if not isinstance(dropped, list):
            self.record("dropped", "fail",
                        "manifest dropped is not a list")
            dropped = []
        dropped = [e for e in dropped if isinstance(e, dict)]
        if not dropped:
            skipped = manifest.get("skipped_tables") or {}
            if not isinstance(skipped, dict):
                self.record("dropped.skipped_tables", "fail",
                            "manifest skipped_tables is not a "
                            "JSON object")
                skipped = {}
            for table, info in skipped.items():
                if not isinstance(info, dict):
                    info = {}
                kind = table[3:] if table.startswith("v2_") else table
                dropped.append({
                    "kind": kind,
                    "source_count": (info or {}).get("rows", 0),
                    "reason": (info or {}).get(
                        "reason",
                        "skipped by the exporter (see manifest)"),
                    "target_expected_count": 0,
                })
            dropped_tables = manifest.get("dropped_tables") or {}
            if not isinstance(dropped_tables, dict):
                self.record("dropped.dropped_tables", "fail",
                            "manifest dropped_tables is not a "
                            "JSON object")
                dropped_tables = {}
            for table, info in dropped_tables.items():
                if not isinstance(info, dict):
                    info = {}
                dropped.append({
                    "kind": table,
                    "source_count": (info or {}).get("rows", 0),
                    "reason": "no PG table for this kind; rows dropped "
                              "at export",
                    "target_expected_count": 0,
                })
        if not dropped:
            self.record("dropped", "skip", "manifest lists no dropped kinds")
            return
        for entry in dropped:
            kind = entry.get("kind")
            if not isinstance(kind, str):
                self.record("dropped.entry", "fail",
                            "manifest dropped entry has no "
                            "string kind")
                continue
            spec = KIND_SPECS.get(kind)
            if kind == "plugins":
                # R-M5: `v2_plugins` is NOT expected empty — Phase 0
                # seeds the 8 builtin rows on every fresh target DB.
                # What must be 0 is legacy plugin rows (any `code`
                # outside the builtin set — user decision: no plugin
                # data is migrated at all); the 8 builtins are expected
                # present. Both halves are checked separately.
                try:
                    codes = self.target.plugin_codes()
                except TargetError as exc:
                    self.record("dropped.plugins", "fail", str(exc))
                    continue
                legacy = [c for c in codes
                          if c not in BUILTIN_PLUGIN_CODES]
                missing = [c for c in BUILTIN_PLUGIN_CODES
                           if c not in codes]
                self.record(
                    "dropped.plugins.legacy",
                    "pass" if not legacy else "fail",
                    "no legacy plugin rows in target" if not legacy else
                    f"{len(legacy)} legacy plugin row(s) in target "
                    f"({', '.join(sorted(map(str, legacy))[:5])})")
                self.record(
                    "dropped.plugins.builtins",
                    "pass" if not missing else "fail",
                    "all 8 builtin plugin rows present" if not missing else
                    f"missing builtin plugin row(s): {', '.join(missing)}")
                continue
            # Dropped kinds have no import spec, but some still have a
            # target table whose row count must be checked.
            table = spec["table"] if spec else DROPPED_TABLES.get(kind)
            expected = entry.get("target_expected_count", 0)
            if table is None:
                # No PG table for this kind (e.g. legacy v2_log): nothing
                # to count; the drop is verified by the manifest report.
                self.record(f"dropped.{kind}", "skip",
                            f"no target table; manifest reports "
                            f"{entry.get('source_count')} source row(s) "
                            f"dropped ({entry.get('reason', '')})")
                continue
            try:
                n = self.target.count(table)
            except TargetError as exc:
                self.record(f"dropped.{kind}", "fail", str(exc))
                continue
            self.record(f"dropped.{kind}",
                        "pass" if n == expected else "fail",
                        f"target={n} expected={expected} "
                        f"({entry.get('reason', '')})")

    def check_retention(self, manifest):
        if self.target is None or manifest is None:
            self.record("retention", "skip",
                        "needs a manifest and a target")
            return
        # Round-22 (`round22_verify_manifest_shapes`).
        if ("retention_cutoffs" in manifest
                and manifest.get("retention_cutoffs") is not None
                and not isinstance(manifest.get("retention_cutoffs"), dict)):
            self.record("retention", "fail",
                        "manifest retention_cutoffs is not a "
                        "JSON object")
            return
        cutoffs = self._retention_cutoffs(manifest)
        if not cutoffs:
            if "retention_cutoffs" in manifest:
                self.record("retention", "skip",
                            "manifest declares explicit retention_cutoffs "
                            "with every kind keep-all (null); no pruning "
                            "to check")
            else:
                self.record("retention", "skip",
                            "manifest declares no retention cutoffs "
                            "(neither explicit `retention_cutoffs` nor a "
                            "parseable `exported_at` to derive them from); "
                            "the original's rules (stat 2 months, audit 3 "
                            "months, load history 24h) cannot be checked")
            return
        for kind, cutoff in cutoffs.items():
            spec = KIND_SPECS.get(kind)
            if not spec:
                continue
            col = RETENTION_TS_COLUMN.get(kind)
            if not col:
                continue
            try:
                oldest = self.target.min_ts(spec["table"], col)
                stale = self.target.count_before(
                    spec["table"], col, cutoff)
            except TargetError as exc:
                self.record(f"retention.{kind}", "fail", str(exc))
                continue
            if oldest is None:
                self.record(f"retention.{kind}", "pass",
                            "no rows retained")
            else:
                self.record(f"retention.{kind}",
                            "pass" if stale == 0 else "fail",
                            f"{stale} row(s) older than cutoff={cutoff} "
                            f"(oldest epoch={oldest})")

    def check_admin_override(self, manifest, kinds):
        """Admin-override identity (exporter --override-admin-*): the
        bundle's primary admin user must carry the override email, and
        its password must be a bcrypt hash the Rust verifier accepts
        ($2a$/$2b$/$2y$, cost 10). The password VALUE is never compared
        (write-once credential); only the format is checked. Runs with
        and without a target; the target part checks the imported row."""
        ov = (manifest or {}).get("admin_override")
        if not ov:
            self.record("admin_override", "skip",
                        "manifest declares no admin override")
            return
        # Round-22 (`round22_verify_manifest_shapes`).
        if not isinstance(ov, dict):
            self.record("admin_override", "fail",
                        "manifest admin_override is not a "
                        "JSON object")
            return
        uid = ov.get("user_id")
        if not _is_int_round22(uid):
            self.record("admin_override.bundle", "fail",
                        "manifest admin_override user_id is "
                        "not an integer")
            return
        if not isinstance(ov.get("new_email"), str):
            self.record("admin_override.bundle.email", "fail",
                        "manifest admin_override new_email is "
                        "not a string")
            return
        want_email = ov["new_email"].strip().lower()
        users = (kinds or {}).get("users") or []
        row = next((r for r in users
                    if isinstance(r, dict) and r.get("id") == uid), None)
        if row is None:
            self.record("admin_override.bundle", "fail",
                        f"admin user id {uid} not in bundle")
            return
        self.record("admin_override.bundle.is_admin",
                    "pass" if row.get("is_admin") else "fail",
                    "bundle override user is_admin"
                    if row.get("is_admin") else
                    "bundle override user is NOT an admin")
        got = row.get("email").strip().lower() \
            if isinstance(row.get("email"), str) else "" 
        self.record("admin_override.bundle.email",
                    "pass" if got == want_email else "fail",
                    f"bundle admin email={row.get('email')!r} "
                    f"expected={ov.get('new_email')!r}")
        if ov.get("password_changed"):
            pw = row.get("password") or ""
            ok = isinstance(pw, str) and (
                pw.startswith("$2b$10$") or pw.startswith("$2y$10$")
                or pw.startswith("$2a$10$"))
            self.record("admin_override.bundle.password_format",
                        "pass" if ok else "fail",
                        "bcrypt cost-10 hash ($2b$/$2y$/$2a$)"
                        if ok else
                        "password is not a bcrypt cost-10 hash "
                        f"(prefix {str(pw)[:7]!r})")
        if self.target is not None:
            try:
                trows = self.target.fetch_chunk(
                    "v2_user", [("email", "email", "str"),
                                ("is_admin", "is_admin", "bool")],
                    "id", uid, uid)
            except TargetError as exc:
                self.record("admin_override.target", "fail", str(exc))
                return
            if not trows:
                self.record("admin_override.target", "fail",
                            f"admin user id {uid} not in target")
                return
            self.record("admin_override.target.is_admin",
                        "pass" if trows[0].get("is_admin") else "fail",
                        "target override user is_admin"
                        if trows[0].get("is_admin") else
                        "target override user is NOT an admin")
            temail = trows[0].get("email").strip().lower() \
                if isinstance(trows[0].get("email"), str) else "" 
            self.record("admin_override.target.email",
                        "pass" if temail == want_email else "fail",
                        f"target admin email={trows[0].get('email')!r} "
                        f"expected={ov.get('new_email')!r}")

    def check_ticket_is_admin(self, kinds_present):
        if self.target is None or "ticket_messages" not in kinds_present:
            return
        try:
            n = self.target.ticket_is_admin_violations()
        except TargetError as exc:
            self.record("tickets.is_admin", "fail", str(exc))
            return
        if n is None:
            self.record("tickets.is_admin", "skip",
                        "v2_ticket_message.is_admin column absent in target")
        else:
            self.record("tickets.is_admin",
                        "pass" if n == 0 else "fail",
                        f"{n} message(s) with wrong is_admin" if n else "")


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def build_report(verifier, bundle_info):
    passed = sum(1 for c in verifier.checks if c["status"] == "pass")
    failed = sum(1 for c in verifier.checks if c["status"] == "fail")
    skipped = sum(1 for c in verifier.checks if c["status"] == "skip")
    return {
        "bundle": bundle_info,
        "summary": {"pass": passed, "fail": failed, "skip": skipped,
                    "overall": ("FAIL" if failed else
                                "PASS_WITH_SKIPS" if skipped else "PASS")},
        "checks": verifier.checks,
    }


def main(argv=None):
    ap = argparse.ArgumentParser(
        description="Verify a migration bundle against the Postgres target.")
    ap.add_argument("--bundle", required=True,
                    help="v1 bundle.json file or v2 bundle directory")
    ap.add_argument("--target", choices=["psql", "sqlite"], default="psql")
    ap.add_argument("--sqlite-db", help="SQLite stand-in database path")
    ap.add_argument("--bundle-only", action="store_true",
                    help="verify manifest <-> bundle only, no target")
    ap.add_argument("--out", help="write the JSON report to this file")
    ap.add_argument("--verify-credentials", action="store_true",
                    help="include write-once credential columns "
                         "(password/uuid/token) in the user hash; only "
                         "valid immediately after a fresh import")
    args = ap.parse_args(argv)

    bundle_path = Path(args.bundle)
    try:
        version, manifest, kinds, bundle_info = load_bundle(bundle_path)
    except BundleError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    bundle_info["format_version"] = version

    target = None
    if not args.bundle_only:
        if args.target == "psql":
            dsn = os.environ.get("MIGRATE_VERIFY_DSN")
            if not dsn:
                print("ERROR: target=psql needs MIGRATE_VERIFY_DSN in the "
                      "environment (a Postgres DSN; never pass it on the "
                      "command line, it would land in shell history).",
                      file=sys.stderr)
                return 2
            target = PsqlTarget(dsn)
        else:
            if not args.sqlite_db:
                print("ERROR: target=sqlite needs --sqlite-db.",
                      file=sys.stderr)
                return 2
            try:
                target = SqliteTarget(args.sqlite_db)
            except TargetError as exc:
                print(f"ERROR: {exc}", file=sys.stderr)
                return 2

    try:
        return _verify_loaded_bundle(args, bundle_path, manifest, kinds, bundle_info, target)
    finally:
        if target is not None:
            target.close()


def _verify_loaded_bundle(args, bundle_path, manifest, kinds, bundle_info, target):
    v = Verifier(target=target,
                 verify_credentials=args.verify_credentials)
    v.check_manifest_integrity(bundle_path, manifest, kinds)
    v.check_tallies(manifest)
    # The stat_users aggregation check is bundle-only (no target
    # needed): it proves the fold preserved traffic totals exactly.
    v.check_stat_users_aggregation(manifest, kinds)
    kinds_meta = (manifest or {}).get("kinds", {})
    manifest_files = (manifest or {}).get("files") or []
    # Order and plan hashes can use a projection only after the
    # manifest declarations and the target placeholder are verified.
    v.check_sentinel(manifest, kinds)
    for kind in sorted(kinds):
        v.check_kind(kind, kinds[kind], kinds_meta.get(kind), manifest_files)
    # Kinds declared in the manifest but absent from the bundle files.
    for kind in sorted(kinds_meta):
        # Round-26 D26-P2-4: plugins declaration is
        # importer-accepted-and-dropped; not a failure.
        if kind not in kinds and kind != "plugins":
            v.record(f"{kind}.counts", "fail",
                     "declared in manifest but no bundle rows loaded")
    if target is not None:
        v.check_sequences(set(kinds))
        v.check_fk_integrity(set(kinds))
        v.check_new_state_tables()
        v.check_ticket_is_admin(set(kinds))
        v.check_hidden_plans(manifest, kinds)
        v.check_dropped(manifest)
        v.check_retention(manifest)
    # The admin-override identity check also runs with or without a
    # target (bundle part always; target part only with one).
    v.check_admin_override(manifest, kinds)

    report = build_report(v, bundle_info)
    overall = report["summary"]["overall"]
    print(f"Migration verification: {overall} "
          f"({report['summary']['pass']} pass, "
          f"{report['summary']['fail']} fail, "
          f"{report['summary']['skip']} skip)")
    for c in v.checks:
        mark = {"pass": "PASS", "fail": "FAIL", "skip": "SKIP"}[c["status"]]
        line = f"  [{mark}] {c['name']}"
        if c["detail"]:
            line += f" -- {c['detail']}"
        print(line)
    if target is not None and target.kind == "sqlite":
        print("NOTE: target was the SQLite stand-in. UNVERIFIED without "
              "real Postgres: the psql adapter SQL, sequence state, "
              "TIMESTAMPTZ conversion, jsonb canonicalization, and "
              "Postgres-only constraints.")
    if args.out:
        try:
            Path(args.out).write_text(
                json.dumps(report, ensure_ascii=False, indent=2),
                encoding="utf-8")
        except OSError as exc:
            print(f"ERROR: cannot write report to {args.out}: "
                  f"{exc}", file=sys.stderr)
            return 2
        print(f"Report written to {args.out}")
    return 0 if overall.startswith("PASS") else 1


if __name__ == "__main__":
    sys.exit(main())
