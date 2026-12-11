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
import os
import re
import sqlite3
import subprocess
import sys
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
    """`field1|field2|...` with fields in declared order. `fields` is a list
    of (bundle_field, pg_column, type); the row dict is keyed by bundle
    field for bundle rows and by pg column for target rows -- the adapter
    normalizes target rows to bundle-field keys first."""
    return "|".join(canon_value(row.get(name)) for name, _col, _typ in fields)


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
        "fields": _f(("name", "str"), ("value", "str")),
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
                     ("remind_expire", "bool"),
                     ("remind_traffic", "bool"), ("expired_at", "ts"),
                     ("next_reset_at", "ts"), ("last_reset_at", "ts"),
                     ("reset_count", "int"), ("remarks", "str"),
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
                     ("actual_commission_balance", "int"), ("paid_at", "ts"),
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
    ("v2_gift_card_template", "admin_id", "v2_user"),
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
    ("v2_admin_audit_log", "admin_id", "v2_user"),
    ("v2_server_machine_load_history", "machine_id", "v2_server_machine"),
    ("personal_access_tokens", "tokenable_id", "v2_user"),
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


def plan_transfer_to_bytes(value):
    """Same heuristic as the importer's plan_transfer_to_bytes: a value
    below 1,048,576 is a GB count, anything larger is already bytes."""
    if value is None:
        return None
    try:
        n = int(value)
    except (TypeError, ValueError):
        return value
    return n * GB if n < 1_048_576 else n


def parse_rate_to_bps(rate, rate_bps):
    """Mirror of the importer's parse_rate_to_bps: explicit rate_bps wins;
    else a decimal string (4-decimal truncation). The importer's known
    cosmetic bug (negative input -> wrong positive) is NOT reproduced here:
    a negative rate in a bundle is a data defect and is reported by the
    bundle-sanity check instead of being hashed as if it were correct."""
    if rate_bps is not None:
        return rate_bps
    if rate is None:
        return 10000
    s = str(rate).strip()
    if not s:
        return 10000
    neg = s.startswith("-")
    if neg:
        s = s[1:]
    whole, _, frac = s.partition(".")
    whole_n = int(whole) if whole else 0
    frac_n = int((frac + "0000")[:4]) if frac else 0
    value = whole_n * 10000 + frac_n
    return -value if neg else value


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
        if isinstance(value, float) and value.is_integer():
            return str(int(value))
        return str(value)
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def ip_int_to_dotted(value):
    if value is None:
        return None
    if isinstance(value, str):
        return value
    try:
        n = int(value)
    except (TypeError, ValueError):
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
    except (TypeError, ValueError):
        return None
    return n if n > 0 else None


def _json_or_none(value):
    """JSON column value: a JSON value passes through; a JSON-encoded
    string is parsed; an unparseable string is kept verbatim (the
    importer does the same for nullable JSONB cells)."""
    if value is None:
        return None
    if isinstance(value, str):
        try:
            return json.loads(value)
        except (ValueError, TypeError):
            return value
    return value


def _int_or_none(value):
    if value is None:
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return value


def transform_v1_row(kind, row):
    """Return a copy of a v1 bundle row with PG-ready values, keyed by the
    bundle field names the hash spec uses. Unknown fields are dropped
    (the importer ignores them too)."""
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
                explicit = json.loads(explicit)
            except ValueError:
                explicit = None
        if isinstance(explicit, dict):
            prices.update(explicit)
        out["prices"] = prices
        for flag in ("show", "sell", "renew"):
            if out.get(flag) is None:
                out[flag] = True
    elif kind == "servers":
        out["rate_bps"] = parse_rate_to_bps(row.get("rate"), row.get("rate_bps"))
        if out.get("code") == "":
            out["code"] = None
        if out.get("port") is not None:
            out["port"] = str(out["port"])
        if out.get("show") is None:
            out["show"] = True
        if out.get("enabled") is None:
            out["enabled"] = True
        # machine_id dangling -> NULL is target-dependent; the bundle-side
        # hash keeps the bundle value and the target-side comparison skips
        # rows the importer reports as skipped (see verify_target()).
    elif kind == "users":
        out["last_login_ip"] = ip_int_to_dotted(row.get("last_login_ip"))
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


def _normalize_kind_meta(kind, meta):
    """One manifest.kinds entry -> internal form. `count` is the rows the
    bundle holds for the kind (exporter `exported`, Step 4 `count`);
    `files` is the ordered list of chunk files for the kind (`bundle.json`
    kinds: ["bundle.json"]); `tallies` is the per-kind reconciliation
    tallies, or None when the manifest shape carries none."""
    meta = dict(meta or {})
    files = meta.get("files")
    if files is None:
        single = meta.get("file")
        files = [single] if single else []
    count = meta.get("exported", meta.get("count"))
    tallies = None
    if any(f in meta for f in TALLY_FIELDS):
        tallies = {f: meta.get(f, 0) for f in TALLY_FIELDS}
    latest = meta.get("latest_run")
    latest_tallies = None
    if isinstance(latest, dict) and any(f in latest for f in TALLY_FIELDS):
        latest_tallies = {f: latest.get(f, 0) for f in TALLY_FIELDS}
    return {
        "count": count,
        "files": list(files),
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
    q = dict(q or {})
    files = q.get("files")
    if files is None:
        single = q.get("file")
        files = [single] if single else []
    return {
        "count": q.get("count", 0),
        "files": list(files),
        "file": q.get("file"),
        "sha256": q.get("sha256"),
        "reasons": q.get("reasons") or {},
    }


def _normalize_orphans(manifest):
    """-> {"orders_missing_plan": [{order_id, missing_plan_id}], ...}.
    Exporter spelling is `orphans.orders_missing_plan`; Step 4 spelling
    is top-level `orphan_plan_orders` with `old_plan_id`."""
    orphans = manifest.get("orphans")
    entries = []
    if isinstance(orphans, dict):
        entries = orphans.get("orders_missing_plan") or []
    elif manifest.get("orphan_plan_orders"):
        entries = manifest.get("orphan_plan_orders") or []
    norm = []
    for e in entries:
        if not isinstance(e, dict):
            continue
        missing = e.get("missing_plan_id", e.get("old_plan_id"))
        norm.append({"order_id": e.get("order_id"),
                     "missing_plan_id": missing})
    out = {"orders_missing_plan": norm}
    if isinstance(orphans, dict):
        out["orders_missing_user_quarantined"] = (
            orphans.get("orders_missing_user_quarantined") or [])
    return out


def _manifest_shape(manifest):
    """'exporter-v2' when the manifest carries the exporter shape
    (top-level `files` array, or any kind with `exported`/`files`);
    otherwise 'step4-schema'."""
    if isinstance(manifest.get("files"), list):
        return "exporter-v2"
    kinds_meta = manifest.get("kinds", {}) or {}
    for meta in kinds_meta.values():
        if isinstance(meta, dict) and ("exported" in meta
                                       or "files" in meta):
            return "exporter-v2"
    return "step4-schema"


def normalize_manifest(manifest):
    """Return (normalized_manifest, shape). The normalized manifest has
    the same top-level keys, with `kinds`, `quarantine` and `orphans`
    replaced by their internal forms (see above) and `shape` recorded."""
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


def load_bundle(path: Path):
    """Returns (version, manifest_or_None, kinds) where kinds maps
    kind -> list of bundle-side rows already in canonical (PG-ready) form.
    v1: a single JSON file. v2: a directory with manifest.json."""
    if path.is_file():
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (ValueError, OSError) as exc:
            raise BundleError(f"cannot parse bundle file {path}: {exc}")
        if not isinstance(data, dict):
            raise BundleError("v1 bundle must be a JSON object")
        kinds = {}
        for kind, spec in KIND_SPECS.items():
            key = spec.get("bundle_key", kind)
            if key not in data:
                continue
            if kind == "settings":
                rows = [
                    {"name": name, "value": encode_setting_value(value)}
                    for name, value in sorted(data["settings"].items())
                ]
                kinds[kind] = rows
            else:
                rows = data[key]
                if not isinstance(rows, list):
                    raise BundleError(f"bundle key {key!r} must be a list")
                kinds[kind] = [transform_v1_row(kind, r) for r in rows]
        return 1, None, kinds, {"bundle_file": str(path)}
    if path.is_dir():
        manifest_path = path / "manifest.json"
        if not manifest_path.is_file():
            raise BundleError(f"bundle directory {path} has no manifest.json")
        try:
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except (ValueError, OSError) as exc:
            raise BundleError(f"cannot parse manifest: {exc}")
        manifest, shape = normalize_manifest(manifest)
        kinds = {}
        kinds_meta = manifest.get("kinds", {})
        # Small kinds live in bundle.json (same shape as v1).
        bundle_json = path / "bundle.json"
        small = {}
        if bundle_json.is_file():
            try:
                small = json.loads(bundle_json.read_text(encoding="utf-8"))
            except (ValueError, OSError) as exc:
                raise BundleError(f"cannot parse bundle.json: {exc}")
        for kind, meta in kinds_meta.items():
            if kind not in KIND_SPECS:
                # Unknown kind in the manifest: count it, but it cannot be
                # hash-verified without a spec -- flagged by the caller.
                kinds[kind] = None
                continue
            files = meta.get("files") or []
            if "bundle.json" in files:
                key = KIND_SPECS[kind].get("bundle_key", kind)
                raw = small.get(key, [])
                if kind == "settings":
                    rows = [
                        {"name": n, "value": encode_setting_value(v)}
                        for n, v in sorted(small.get("settings", {}).items())
                    ]
                else:
                    if not isinstance(raw, list):
                        raise BundleError(
                            f"bundle.json key {key!r} must be a list")
                    rows = [transform_v1_row(kind, r) for r in raw]
                kinds[kind] = rows
                continue
            # JSONL kind: every listed chunk file in order. An empty
            # `files` list is a legitimate empty kind (the exporter
            # emits one for every kind, even with zero rows) -- NOT an
            # error; the old loader raised here, which is exactly the
            # `admin_audit_logs` failure on real exporter bundles.
            rows = []
            for fname in files:
                fpath = path / fname
                if not fpath.is_file():
                    raise BundleError(
                        f"manifest kind {kind!r} file missing: {fname}")
                with fpath.open(encoding="utf-8") as fh:
                    for lineno, line in enumerate(fh, 1):
                        line = line.strip()
                        if not line:
                            continue
                        try:
                            row = json.loads(line)
                        except ValueError as exc:
                            raise BundleError(
                                f"{fname}:{lineno}: invalid JSON: {exc}")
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
            # v2 rows are PG-ready by contract; normalize only types
            # the JSON file cannot express (none -- JSON is the type).
            kinds[kind] = rows
        return 2, manifest, kinds, {"bundle_dir": str(path),
                                    "manifest_shape": shape}
    raise BundleError(f"bundle path does not exist: {path}")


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


def bundle_rows_sorted(kind, rows):
    spec = KIND_SPECS[kind]
    id_col = spec["id_col"]
    if id_col == "name":
        return sorted(rows, key=lambda r: (r.get("name") or ""))
    return sorted(rows, key=lambda r: (r.get("id") is None, r.get("id") or 0))


def bundle_money_sum(kind, rows, field):
    """Sum a money column over bundle rows. Dotted paths (prices.monthly)
    resolve into the JSON map; missing/NULL entries count as 0."""
    total = 0
    if "." in field:
        base, key = field.split(".", 1)
        for r in rows:
            m = r.get(base)
            if isinstance(m, dict) and isinstance(m.get(key), (int, float)):
                total += int(m[key])
        return total
    for r in rows:
        v = r.get(field)
        if isinstance(v, (int, float)):
            total += int(v)
    return total

# ---------------------------------------------------------------------------
# Target adapters. Both expose the same interface; rows are returned as
# dicts keyed by BUNDLE field name with Python values (int/str/bool/None/
# parsed JSON), so the canonicalizer is shared and identical for both sides.
# ---------------------------------------------------------------------------

class TargetError(Exception):
    pass


def _decode_value(raw, typ):
    """Decode one raw target value (str from psql TSV, or a native
    sqlite3 value) into a Python value of the declared type."""
    if raw is None or raw == NULL_SENTINEL:
        return None
    if typ == "int":
        return int(raw)
    if typ == "bool":
        if isinstance(raw, bool):
            return raw
        if isinstance(raw, (int, float)):
            return bool(raw)
        return str(raw).strip().lower() in ("1", "t", "true")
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
                return None
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=timezone.utc)
            return int(dt.timestamp())
    if typ == "json":
        if isinstance(raw, (dict, list)):
            return raw
        if isinstance(raw, (bytes, bytearray)):
            raw = bytes(raw).decode("utf-8")
        try:
            return json.loads(raw)
        except (ValueError, TypeError):
            return raw  # unparseable cell kept verbatim, like the importer
    return raw if isinstance(raw, str) else str(raw)


def _b64encode_text(sql_expr):
    return f"COALESCE(encode(convert_to(({sql_expr})::text, 'UTF8'), 'base64'), '{NULL_SENTINEL}')"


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

    @staticmethod
    def _split_dsn(dsn):
        """-> (safe_dsn, password_or_None). The safe DSN is the same
        connection string with the password removed, so it can go on
        the argv; the password travels via `PGPASSWORD` only. Handles
        `postgresql://` URLs (percent-decoded) and `keyword=value`
        DSNs (`password=...` / `password='...'` tokens). Anything else
        is passed through unchanged with no password extracted."""
        from urllib.parse import unquote, urlsplit, urlunsplit
        if "://" in dsn:
            parts = urlsplit(dsn)
            password = unquote(parts.password) if parts.password else None
            userinfo = ""
            if parts.username:
                userinfo = parts.username + "@"
            hostport = parts.hostname or ""
            if ":" in hostport:  # IPv6 literal: re-add the brackets
                hostport = f"[{hostport}]"
            if parts.port:
                hostport += f":{parts.port}"
            netloc = userinfo + hostport
            safe = urlunsplit((parts.scheme, netloc, parts.path,
                               parts.query, parts.fragment))
            return safe, password
        match = re.search(r"(?:^|\s)password=(?:'([^']*)'|(\S+))", dsn)
        if match:
            password = match.group(1) if match.group(1) is not None \
                else match.group(2)
            safe = dsn[:match.start()] + dsn[match.end():]
            return re.sub(r"\s+", " ", safe).strip(), password
        return dsn, None

    def _run(self, sql):
        safe_dsn, password = self._split_dsn(self.dsn)
        env = dict(os.environ)
        if password:
            env["PGPASSWORD"] = password
        try:
            proc = subprocess.run(
                [self.psql, safe_dsn, "-v", "ON_ERROR_STOP=1",
                 "-A", "-t", "-F", "\t", "-c", sql],
                capture_output=True, text=True, timeout=600, env=env)
        except FileNotFoundError:
            raise TargetError(
                "psql not found (set MIGRATE_VERIFY_PSQL or install "
                "postgresql-client); cannot reach Postgres")
        except subprocess.TimeoutExpired:
            raise TargetError("psql query timed out after 600s")
        if proc.returncode != 0:
            raise TargetError(f"psql failed: {proc.stderr.strip()[:500]}")
        rows = []
        for line in proc.stdout.splitlines():
            if line == "":
                continue
            rows.append(line.split("\t"))
        return rows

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
        out = {}
        for (name, _col, typ), raw in zip(fields, raw_row):
            if typ in ("str", "json") and raw != NULL_SENTINEL:
                try:
                    raw = base64.b64decode(raw).decode("utf-8")
                except (ValueError, UnicodeDecodeError):
                    pass
            out[name] = _decode_value(raw, typ)
        return out

    def count(self, table):
        rows = self._run(f"SELECT COUNT(*) FROM {self._q(table)}")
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

    def min_ts(self, table, col):
        rows = self._run(
            f"SELECT EXTRACT(EPOCH FROM MIN({self._q(col)}))::bigint "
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
            f"SELECT plan_id FROM {self._q('v2_order')} WHERE id = {int(order_id)}")
        return None if not rows else int(rows[0][0])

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
        self.conn = sqlite3.connect(db_path)
        self.conn.row_factory = sqlite3.Row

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
        return None if row is None else int(row[0])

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
              ("parent_id", "v2_user")],
    # Orders (blocker-5): the importer NULLs a dangling coupon_id /
    # payment_id and counts it; the bundle keeps the value verbatim +
    # warned, so the evidence is preserved and the verifier emulates
    # the importer. This is option (b) — the bundle stays a faithful
    # copy of the source; nulling at export time (option (a)) would
    # erase the evidence of dangling references.
    "orders": [("coupon_id", "v2_coupon"),
               ("payment_id", "v2_payment")],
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
        if manifest_kind:
            declared = manifest_kind.get("hash_fields")
            if declared:
                # Manifest-declared field list wins (Step 2/3 may extend
                # a kind); each entry is [field, type] or a plain field
                # name (type looked up from the built-in spec).
                by_name = {n: t for n, _c, t in fields}
                rebuilt = []
                for entry in declared:
                    if isinstance(entry, (list, tuple)):
                        name, typ = entry[0], entry[1]
                    else:
                        name, typ = entry, by_name.get(entry, "str")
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
        if manifest_kind and manifest_kind.get("chunk_hashes"):
            return [(c["first_id"], c["last_id"], c.get("sha256"),
                     c.get("rows")) for c in manifest_kind["chunk_hashes"]]
        if manifest_files:
            entries = [f for f in manifest_files
                       if f.get("kind") == kind
                       and f.get("path") != "bundle.json"]
            if entries and all(e.get("min_id") is not None
                               and e.get("max_id") is not None
                               for e in entries):
                return [(e["min_id"], e["max_id"], None, e.get("rows"))
                        for e in entries]
        if not rows:
            return [(None, None, None, 0)]
        if spec["id_col"] == "name":
            return [(None, None, None, len(rows))]
        ids = [r.get("id") for r in rows if r.get("id") is not None]
        if not ids:
            return [(None, None, None, len(rows))]
        return [(min(ids), max(ids), None, len(rows))]

    @staticmethod
    def _rows_in_range(kind, rows, first_id, last_id):
        spec = KIND_SPECS[kind]
        if spec["id_col"] == "name" or first_id is None:
            return rows
        return [r for r in rows
                if r.get("id") is not None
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
        sha_cache = {}

        def file_sha256(fpath):
            if fpath not in sha_cache:
                sha_cache[fpath] = sha256_file(bundle_path / fpath)
            return sha_cache[fpath]

        def verify_file(kind, fname, want_sha):
            fpath = bundle_path / fname
            if not fpath.is_file():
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
            got = file_sha256(fname)
            self.record(
                f"manifest.{kind}.sha256",
                "pass" if got == want_sha else "fail",
                f"file={fname} sha256={got[:16]}..." if got != want_sha
                else f"file={fname}")

        top_files = manifest.get("files") or []
        top_by_path = {}
        for entry in top_files:
            fpath = entry.get("path")
            if fpath:
                top_by_path.setdefault(fpath, entry)
        for entry in top_files:
            verify_file(entry.get("kind"), entry.get("path"),
                        entry.get("sha256"))
        for kind, meta in kinds_meta.items():
            for fname in meta.get("files") or []:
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
                        continue
                    verify_file(kind, fname, meta.get("sha256"))
                    continue
                verify_file(kind, fname, meta.get("sha256"))
            # Small kinds: rows_in_bundle_json must match the loaded rows.
            if kinds is not None and meta.get("rows_in_bundle_json") is not None:
                loaded = kinds.get(kind)
                want_rows = meta["rows_in_bundle_json"]
                got_rows = len(loaded) if loaded is not None else None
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
                    "pass" if got == want_bundle_sha else "fail",
                    "file=bundle.json" if got == want_bundle_sha else
                    f"sha256 mismatch: got {got[:16]}...")
        # Quarantine: every listed file exists and matches its hash, and
        # the total line count matches the declared count. Quarantined
        # rows are NOT in any kind count.
        q = manifest.get("quarantine") or {}
        q_files = q.get("files") or []
        if q_files or q.get("count", 0) > 0:
            total_lines = 0
            for fname in q_files:
                # Files already covered by the top-level files[] loop
                # above were verified there (same check name); only
                # verify here when the manifest lists the file solely
                # under quarantine (Step 4 shape).
                if fname not in top_by_path:
                    verify_file("quarantine", fname, q.get("sha256"))
                qpath = bundle_path / fname
                if qpath.is_file():
                    with qpath.open(encoding="utf-8") as fh:
                        total_lines += sum(1 for line in fh if line.strip())
            self.record(
                "manifest.quarantine.count",
                "pass" if total_lines == q.get("count", 0) else "fail",
                f"declared={q.get('count', 0)} files_hold={total_lines}")
            if not q_files and q.get("count", 0) > 0:
                self.record("manifest.quarantine.sha256", "fail",
                            "quarantine rows declared but no file listed")
        elif q.get("file"):
            qpath = bundle_path / q["file"]
            if qpath.is_file() and q.get("sha256"):
                got = sha256_file(qpath)
                self.record(
                    "manifest.quarantine.sha256",
                    "pass" if got == q["sha256"] else "fail",
                    f"file={q['file']}" if got == q["sha256"]
                    else f"sha256 mismatch: got {got[:16]}...")
            elif q.get("count", 0) > 0:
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
        any_tallies = any(m.get("tallies") is not None
                          for m in kinds_meta.values())
        if not any_tallies:
            self.record("tallies", "skip",
                        "manifest declares no per-kind tallies "
                        "(Step 4 schema shape); reconciliation not checked")
            return
        resumed = manifest.get("resumed_from") is not None
        for kind in sorted(kinds_meta):
            meta = kinds_meta[kind]
            tallies = (meta.get("latest_run") if resumed
                       else meta.get("tallies"))
            if tallies is None:
                self.record(f"{kind}.tallies", "skip",
                            "no tallies for this kind in the manifest")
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
        meta = (manifest or {}).get("kinds", {}).get("stat_users") or {}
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
        total_u = sum((r.get("u") or 0) for r in rows)
        total_d = sum((r.get("d") or 0) for r in rows)
        keys = {(r.get("user_id"),
                 r.get("server_rate_bps")
                 if r.get("server_rate_bps") is not None else 10_000,
                 r.get("record_type") or "d",
                 r.get("record_at")) for r in rows}
        ok = (len(rows) == agg.get("output_rows")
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
        """Manifest `exported_at` -> unix epoch. The exporter writes an
        ISO-8601 string; Step 4-era manifests wrote unix seconds."""
        value = manifest.get("exported_at")
        if value is None:
            return None
        if isinstance(value, (int, float)):
            return int(value)
        if isinstance(value, str):
            from datetime import datetime, timezone
            try:
                dt = datetime.fromisoformat(
                    value.strip().replace("Z", "+00:00"))
            except ValueError:
                return None
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=timezone.utc)
            return int(dt.timestamp())
        return None

    def _retention_cutoffs(self, manifest):
        """{kind: cutoff_epoch} — the ONE canonical definition (R-M10):
        the original's ResetLog/heartbeat rules anchored at export
        time, except `stat_users` (user-policy most-recent-7-days,
        anchored at the dump's latest `record_at`). The exporter
        writes the exact epochs into
        `retention_cutoffs`; those are consumed verbatim (no grace —
        they are exact). A keep-all kind is written as an explicit
        null: when the key is PRESENT (even all-null), it is
        authoritative and nothing is derived — a null means "keep all",
        not "unknown". Only manifests WITHOUT the key at all derive
        them from `exported_at`: stat 2 calendar months, audit 3
        calendar months, load history 24h (day-clamped, matching the
        importer), minus the export-duration grace. Mail logs and the
        aggregate `v2_stat` are never pruned upstream and get no cutoff."""
        if manifest is None or "retention_cutoffs" not in manifest:
            exported_at = self._exported_at_epoch(manifest or {})
            if exported_at is None:
                return {}
            grace = RETENTION_GRACE_SECONDS
            return {
                "stat_users": sub_months(exported_at, 2) - grace,
                "stat_servers": sub_months(exported_at, 2) - grace,
                "admin_audit_logs": sub_months(exported_at, 3) - grace,
                "machine_load_history": exported_at - 86400 - grace,
            }
        explicit = manifest.get("retention_cutoffs") or {}
        return {k: v for k, v in explicit.items()
                if isinstance(v, (int, float))}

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
        sorted_rows = bundle_rows_sorted(kind, rows)
        # -- counts --
        if manifest_kind is not None:
            declared = manifest_kind.get("count")
            if declared is not None:
                self.record(
                    f"{kind}.counts.manifest_vs_bundle",
                    "pass" if declared == len(rows) else "fail",
                    f"manifest={declared} bundle_rows={len(rows)}")
        if self.target is not None:
            try:
                target_count = self.target.count(spec["table"])
            except TargetError as exc:
                self.record(f"{kind}.counts.target", "fail", str(exc))
                return
            self.record(
                f"{kind}.counts.bundle_vs_target",
                "pass" if target_count == len(rows) else "fail",
                f"bundle_rows={len(rows)} target={target_count}")
        # -- chunk hashes --
        fields = self._fields_for(kind, manifest_kind)
        if kind == "users" and any(r.get("id") is None for r in rows):
            n = sum(1 for r in rows if r.get("id") is None)
            self.record(
                f"{kind}.hash", "skip",
                f"{n} bundle user(s) have no legacy id (fresh sequence "
                "ids); per-row hash comparison requires preserved ids -- "
                "counts and money still checked")
        else:
            for first_id, last_id, want, _n in self._chunk_defs(
                    kind, sorted_rows, manifest_kind, manifest_files):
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
                        if bundle_hash != want else "")
                if self.target is not None:
                    try:
                        target_rows = self.target.fetch_chunk(
                            spec["table"], fields, spec["id_col"],
                            first_id, last_id)
                    except TargetError as exc:
                        self.record(f"{kind}.hash.target.{label}", "fail",
                                    str(exc))
                        continue
                    target_rows = self._adjust_target_rows(
                        kind, chunk_rows, target_rows)
                    target_hash = chunk_hash(target_rows, fields)
                    self.record(
                        f"{kind}.hash.bundle_vs_target.{label}",
                        "pass" if target_hash == bundle_hash else "fail",
                        f"bundle={bundle_hash[:16]}... "
                        f"target={target_hash[:16]}... "
                        f"({len(chunk_rows)} bundle rows, "
                        f"{len(target_rows)} target rows)"
                        if target_hash != bundle_hash else
                        f"{len(chunk_rows)} rows")
        # -- money --
        money_cols = []
        if manifest_kind is not None and manifest_kind.get("money_columns"):
            money_cols = [(f, f) for f in manifest_kind["money_columns"]]
        else:
            money_cols = spec["money"]
        # Source-side money check (blocker-1): when the manifest
        # declares source sums (currently plan prices, integer cents),
        # the bundle sum must match them — otherwise a lost price would
        # pass vacuously as bundle 0 == target 0. Runs with and without
        # a target; an unparseable source value fails loudly too.
        source_money = ((manifest_kind or {}).get("source_money") or {})
        if (manifest_kind or {}).get("source_money_unparseable"):
            self.record(f"{kind}.money.source_unparseable", "fail",
                        f"{manifest_kind['source_money_unparseable']} "
                        "source money value(s) could not be parsed "
                        "(see manifest source_money_unparseable)")
        for field, _label in money_cols:
            b_sum = bundle_money_sum(kind, rows, field)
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

    def _adjust_target_rows(self, kind, bundle_rows, target_rows):
        """Apply the importer's documented behaviours so the comparison
        tests the importer, not the spec: (a) a bundle row with no
        created_at/updated_at gets NOW() on import -- blank both sides;
        (b) a dangling machine/parent/invite reference is NULLed on
        import -- if the referenced row does not exist in the target,
        treat the target NULL as equal to the bundle value."""
        by_id = {}
        for r in bundle_rows:
            key = r.get("name") if KIND_SPECS[kind]["id_col"] == "name" else r.get("id")
            if key is not None:
                by_id[key] = r
        out = []
        for t in target_rows:
            key = t.get("name") if KIND_SPECS[kind]["id_col"] == "name" else t.get("id")
            b = by_id.get(key)
            if b is None:
                out.append(t)
                continue
            t = dict(t)
            for col in ("created_at", "updated_at"):
                if b.get(col) is None:
                    t[col] = None
            for col, parent_table in DANGLING_OK.get(kind, []):
                if (b.get(col) is not None and t.get(col) is None
                        and not self.target.row_exists(parent_table, b[col])):
                    t[col] = b[col]
            if kind == "orders":
                # (c) a manual-settlement callback_no
                # (`manual_operation` / `manual_operation-dup-<id>`)
                # is stored as manual_paid=TRUE and callback_no=NULL on
                # import -- treat the target NULL as equal to the bundle
                # marker (blocker-5).
                cb = b.get("callback_no")
                if cb is not None and t.get("callback_no") is None \
                        and _is_manual_callback(cb):
                    t["callback_no"] = cb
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

    def check_sentinel(self, manifest):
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
        orphans = (manifest.get("orphans") or {}).get("orders_missing_plan") or []
        if declared is not None:
            sid = declared.get("id")
            self.record("sentinel.plan.id",
                        "pass" if sid == SENTINEL_PLAN_ID else "fail",
                        f"manifest declares sentinel_plan id={sid}; "
                        f"contract is id={SENTINEL_PLAN_ID}"
                        if sid != SENTINEL_PLAN_ID else f"id={sid}")
            name = declared.get("name")
            if name is not None:
                self.record(
                    "sentinel.plan.name",
                    "pass" if name == SENTINEL_PLAN_NAME else "fail",
                    f"manifest declares sentinel_plan name={name!r}; "
                    f"contract is {SENTINEL_PLAN_NAME!r}"
                    if name != SENTINEL_PLAN_NAME else f"name={name!r}")
            if sid != SENTINEL_PLAN_ID:
                # A wrong declared id is a contract violation, not a
                # target problem: fail here and stop -- no target row
                # under the declared id can satisfy the gate.
                self.record("sentinel.plan.exists", "fail",
                            f"declared sentinel id={sid} is not the "
                            f"contract id={SENTINEL_PLAN_ID}")
                return
        else:
            sid = SENTINEL_PLAN_ID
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
        row = self.target.plan_row(sid)
        if row is None:
            self.record("sentinel.plan.exists", "fail",
                        f"sentinel plan id={sid} not found in v2_plan")
            return
        self.record("sentinel.plan.exists", "pass", f"id={sid}")
        self.record("sentinel.plan.not_sellable",
                    "pass" if (row["show"] is False and row["sell"] is False)
                    else "fail",
                    f"show={row['show']} sell={row['sell']} "
                    "(both must be false)")
        bad = []
        for entry in orphans:
            oid = entry.get("order_id")
            got = self.target.order_plan(oid)
            if got != sid:
                bad.append(oid)
            missing_plan = entry.get("missing_plan_id")
            if missing_plan is not None and self.target.row_exists(
                    "v2_plan", missing_plan):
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

    def check_hidden_plans(self, manifest, kinds=None):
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
        for entry in manifest.get("hidden_plans") or []:
            pid = entry.get("id")
            if pid is not None:
                hidden_ids[pid] = "manifest"
        if kinds is not None:
            for plan in kinds.get("plans") or []:
                if plan.get("show") is False and plan.get("id") is not None:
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
        if not dropped:
            skipped = manifest.get("skipped_tables") or {}
            for table, info in skipped.items():
                kind = table[3:] if table.startswith("v2_") else table
                dropped.append({
                    "kind": kind,
                    "source_count": (info or {}).get("rows", 0),
                    "reason": (info or {}).get(
                        "reason",
                        "skipped by the exporter (see manifest)"),
                    "target_expected_count": 0,
                })
            for table, info in (manifest.get("dropped_tables") or {}).items():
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
                self.record(f"dropped.{kind}", "pass",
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
            except TargetError as exc:
                self.record(f"retention.{kind}", "fail", str(exc))
                continue
            if oldest is None:
                self.record(f"retention.{kind}", "pass",
                            "no rows retained")
            else:
                self.record(f"retention.{kind}",
                            "pass" if oldest >= cutoff else "fail",
                            f"oldest retained row epoch={oldest} "
                            f"cutoff={cutoff}")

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
        uid = ov.get("user_id")
        want_email = (ov.get("new_email") or "").strip().lower()
        users = (kinds or {}).get("users") or []
        row = next((r for r in users if r.get("id") == uid), None)
        if row is None:
            self.record("admin_override.bundle", "fail",
                        f"admin user id {uid} not in bundle")
            return
        got = (row.get("email") or "").strip().lower()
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
                    "v2_user", [("email", "email", "str")],
                    "id", uid, uid)
            except TargetError as exc:
                self.record("admin_override.target", "fail", str(exc))
                return
            if not trows:
                self.record("admin_override.target", "fail",
                            f"admin user id {uid} not in target")
                return
            temail = (trows[0].get("email") or "").strip().lower()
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
                    "overall": "PASS" if failed == 0 else "FAIL"},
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
            target = SqliteTarget(args.sqlite_db)

    v = Verifier(target=target,
                 verify_credentials=args.verify_credentials)
    v.check_manifest_integrity(bundle_path, manifest, kinds)
    v.check_tallies(manifest)
    # The stat_users aggregation check is bundle-only (no target
    # needed): it proves the fold preserved traffic totals exactly.
    v.check_stat_users_aggregation(manifest, kinds)
    kinds_meta = (manifest or {}).get("kinds", {})
    manifest_files = (manifest or {}).get("files") or []
    for kind in sorted(kinds):
        v.check_kind(kind, kinds[kind], kinds_meta.get(kind), manifest_files)
    # Kinds declared in the manifest but absent from the bundle files.
    for kind in sorted(kinds_meta):
        if kind not in kinds:
            v.record(f"{kind}.counts", "fail",
                     "declared in manifest but no bundle rows loaded")
    if target is not None:
        v.check_sequences(set(kinds))
        v.check_fk_integrity(set(kinds))
        v.check_ticket_is_admin(set(kinds))
        v.check_hidden_plans(manifest, kinds)
        v.check_dropped(manifest)
        v.check_retention(manifest)
    # The sentinel declaration is a manifest-only contract check: it runs
    # with or without a target, so a wrong declared id fails loudly even
    # in --bundle-only mode. The target-dependent part skips without one.
    v.check_sentinel(manifest)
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
        Path(args.out).write_text(
            json.dumps(report, ensure_ascii=False, indent=2),
            encoding="utf-8")
        print(f"Report written to {args.out}")
    return 0 if overall == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
