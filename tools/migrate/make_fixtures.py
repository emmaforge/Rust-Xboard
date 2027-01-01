#!/usr/bin/env python3
"""Generate the synthetic migration-bundle fixture in fixtures/good/.

The fixture is a v2 bundle directory: bundle.json (small kinds, v1 shape),
users.jsonl + orders.jsonl + stat_users.jsonl (PG-ready rows), and a
manifest.json whose counts, file SHA-256s and chunk hashes are computed with
the same canonicalizer verify.py uses. All data is synthetic; nothing here
resembles a real user, plan, or secret (the "server_token" is literally
"test-token-123").

The fixture deliberately keeps the Step 4-era manifest shape (per-kind
`file`/`count`/`sha256`/`chunk_hashes`, `orphan_plan_orders`,
`retention_cutoffs`) -- it exercises the verifier's legacy-shape
normalization. The sentinel plan id matches production (0): the fixture
models the POST-import state (its rows are loaded directly into the
SQLite stand-in), so the sentinel row is present as a plan and the orphan
order already points at it. A real exporter bundle never contains a plan
id 0 -- the importer creates the sentinel itself and rejects a bundle
that ships one.

Regenerate with:  python3 make_fixtures.py
"""
import hashlib
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify  # noqa: E402

FIXTURE_DIR = Path(__file__).resolve().parent / "fixtures" / "good"

T0 = 1_700_000_000  # 2023-11-14, synthetic timestamps
T1 = 1_700_000_100

SETTINGS = {
    "site_name": "Test Panel",
    "server_token": "test-token-123",
    "enable_registration": True,
    "max_users": 100,
}

GROUPS = [
    {"id": 1, "name": "Default", "created_at": T0, "updated_at": T1},
]

PLANS = [
    {"id": 10, "group_id": 1, "transfer_enable": 100, "name": "Monthly 100G",
     "month_price": 1000, "quarter_price": 2800, "half_year_price": None,
     "year_price": 10000, "two_year_price": None, "three_year_price": None,
     "onetime_price": None, "reset_price": None,
     "speed_limit": None, "device_limit": None,
     "show": True, "sell": True, "renew": True, "sort": 1,
     "content": "Test plan", "tags": ["test"], "reset_traffic_method": 1,
     "capacity_limit": None, "created_at": T0, "updated_at": T0},
    # Unused plan: HIDDEN by the migration decision, not deleted.
    {"id": 11, "group_id": 1, "transfer_enable": 500, "name": "Old Unused Plan",
     "month_price": 500, "quarter_price": None, "half_year_price": None,
     "year_price": None, "two_year_price": None, "three_year_price": None,
     "onetime_price": None, "reset_price": None, "content": None,
     "speed_limit": None, "device_limit": None, "show": False, "sell": False, "renew": True,
     "sort": 2, "tags": [], "reset_traffic_method": None,
     "capacity_limit": None, "created_at": T0, "updated_at": T0},
    # Sentinel plan for orders whose plan was deleted on the original.
    # Id 0 is the fixed contract constant (Step 3 importer); the fixture
    # models the post-import state, so the row is present here.
    {"id": 0, "group_id": 1, "transfer_enable": 10,
     "name": "已删除套餐", "month_price": 0, "quarter_price": None,
     "half_year_price": None, "year_price": None, "two_year_price": None,
     "three_year_price": None, "onetime_price": None, "reset_price": None,
     "content": None, "speed_limit": None, "device_limit": None,
     "show": False, "sell": False,
     "renew": False, "sort": 99, "tags": [], "reset_traffic_method": None,
     "capacity_limit": 0, "created_at": T0, "updated_at": T0},
]

SERVERS = [
    {"id": 20, "type": "shadowsocks", "code": "ss-01", "parent_id": None,
     "machine_id": None, "group_ids": [1], "route_ids": [], "name": "Test Node",
     "rate": "1.5", "rate_bps": None, "host": "1.2.3.4", "port": "443", "server_port": 443,
     "protocol_settings": {"method": "aes-256-gcm"}, "show": True,
     "enabled": True, "sort": 1, "created_at": T0, "updated_at": T0},
    {"id": 21, "type": "vless", "code": "vless-01", "parent_id": None,
     "machine_id": None, "group_ids": [1], "route_ids": [], "name": "Disabled Node",
     "rate": None, "rate_bps": 10000, "parent_id": None, "host": "5.6.7.8", "port": 443, "server_port": 443,
     "protocol_settings": {}, "show": True, "enabled": False, "sort": 2,
     "created_at": T0, "updated_at": T0},
]


def _user(uid, email, inviter=None, balance=0, commission=0):
    return {
        "id": uid, "invite_user_id": inviter, "parent_id": None,
        "telegram_id": None, "email": email,
        "password": "$2y$10$syntheticbcryptHashForFixtureOnly0000000000",
        "password_algo": None, "password_salt": None,
        "balance": balance, "commission_balance": commission,
        "discount": None, "commission_type": 0, "commission_rate": None,
        "commission_auto_check": True, "t": T0, "u": 1000, "d": 2000,
        "transfer_enable": 107374182400, "banned": False, "is_admin": False,
        "is_staff": False, "last_login_at": T0, "last_login_ip": "1.2.3.4",
        "uuid": f"11111111-1111-4111-8111-111111111{uid:03d}",
        "token": "a" * 29 + f"{uid:03d}", "group_id": 1, "plan_id": 10,
        "speed_limit": None, "device_limit": None, "online_count": 0,
        "last_login_at": T0, "remind_expire": True, "remind_traffic": True,
        "expired_at": 1_800_000_000, "next_reset_at": None,
        "last_reset_at": None, "reset_count": 0, "remarks": None,
        "created_at": T0, "updated_at": T0,
    }


USERS = [
    _user(100, "alice@example.com", balance=5000, commission=250),
    _user(101, "bob@example.com", inviter=100),
    _user(102, "carol@example.com"),
]


def _order(oid, user_id, plan_id, total, status, trade_no):
    return {
        "id": oid, "invite_user_id": None, "user_id": user_id,
        "plan_id": plan_id, "coupon_id": None, "payment_id": None,
        "type": 1, "period": "monthly", "trade_no": trade_no,
        "callback_no": None, "total_amount": total, "handling_amount": 0,
        "discount_amount": 0, "surplus_amount": 0, "surplus_credit": 0,
        "balance_amount": 0, "surplus_order_ids": None, "status": status,
        "commission_status": 0, "commission_balance": 0,
        "actual_commission_balance": None, "paid_at": T1 if status == 3 else None,
        "created_at": T0, "updated_at": T0,
    }


ORDERS = [
    _order(1000, 100, 10, 1000, 3, "T1000"),
    _order(1001, 101, 10, 2000, 3, "T1001"),
    _order(1002, 100, 10, 500, 0, "T1002"),   # pending order
    _order(1003, 102, 0, 3000, 3, "T1003"),  # orphan -> sentinel plan (id 0)
]

STAT_USERS = [
    {"id": 5000, "user_id": 100, "server_rate_bps": 10000, "u": 111, "d": 222,
     "record_type": "d", "record_at": 1_799_000_000,
     "created_at": T0, "updated_at": T0},
    {"id": 5001, "user_id": 101, "server_rate_bps": 15000, "u": 333, "d": 444,
     "record_type": "d", "record_at": 1_799_000_000,
     "created_at": T0, "updated_at": T0},
]


def _write_jsonl(path, rows):
    path.write_text("".join(json.dumps(r, ensure_ascii=False) + "\n" for r in rows),
                    encoding="utf-8", newline="\n")


def _kind_meta(kind, fname, rows, fields, money):
    rows = verify.bundle_rows_sorted(kind, rows)
    ids = [r.get("id") for r in rows if r.get("id") is not None]
    chunk = {
        "chunk": 0,
        "first_id": min(ids) if ids else None,
        "last_id": max(ids) if ids else None,
        "rows": len(rows),
        "sha256": verify.chunk_hash(rows, fields),
    }
    return {
        "file": fname,
        "count": len(rows),
        "sha256": verify.sha256_file(FIXTURE_DIR / fname),
        "min_id": min(ids) if ids else None,
        "max_id": max(ids) if ids else None,
        "hash_fields": [[n, t] for n, _c, t in fields],
        "money_columns": [f for f, _l in money],
        "chunk_size": verify.CHUNK_SIZE_DEFAULT,
        "chunk_hashes": [chunk],
    }


def main():
    FIXTURE_DIR.mkdir(parents=True, exist_ok=True)
    small = {
        "settings": SETTINGS,
        "server_groups": GROUPS,
        "plans": PLANS,
        "servers": SERVERS,
    }
    (FIXTURE_DIR / "bundle.json").write_text(
        json.dumps(small, ensure_ascii=False, indent=2), encoding="utf-8", newline="\n")
    _write_jsonl(FIXTURE_DIR / "users.jsonl", USERS)
    _write_jsonl(FIXTURE_DIR / "orders.jsonl", ORDERS)
    _write_jsonl(FIXTURE_DIR / "stat_users.jsonl", STAT_USERS)

    # Bundle-side canonical rows (v1 kinds go through the importer transforms).
    canonical = {
        "settings": [{"name": n, "value": verify.encode_setting_value(v)}
                     for n, v in sorted(SETTINGS.items())],
        "server_groups": [verify.transform_v1_row("server_groups", r) for r in GROUPS],
        "plans": [verify.transform_v1_row("plans", r) for r in PLANS],
        "servers": [verify.transform_v1_row("servers", r) for r in SERVERS],
        # JSONL kinds: canonical = post-normalize rows, exactly
        # what load_bundle produces (debt defaults, manual_paid,
        # coupon_limit_deducted derivation -- round-11).
        "users": verify._normalize_v2_rows(
            "users", [dict(r) for r in USERS]),
        "orders": verify._normalize_v2_rows(
            "orders", [dict(r) for r in ORDERS]),
        "stat_users": STAT_USERS,
    }
    verify._mirror_order_coupon_deducted(canonical)
    kinds = {}
    for kind, fname in (("settings", "bundle.json"),
                        ("server_groups", "bundle.json"),
                        ("plans", "bundle.json"),
                        ("servers", "bundle.json"),
                        ("users", "users.jsonl"),
                        ("orders", "orders.jsonl"),
                        ("stat_users", "stat_users.jsonl")):
        spec = verify.KIND_SPECS[kind]
        kinds[kind] = _kind_meta(kind, fname, canonical[kind],
                                 spec["fields"], spec["money"])
    manifest = {
        "bundle_format_version": 2,
        "exported_at": 1_799_000_000,
        "source_db": "xboard (synthetic fixture)",
        "exporter": "make_fixtures.py (synthetic)",
        "panel_tz": "Asia/Shanghai",
        "kinds": kinds,
        "sentinel_plan": {"id": 0, "name": "已删除套餐"},
        "orphan_plan_orders": [{"order_id": 1003, "old_plan_id": 7}],
        "hidden_plans": [{"id": 11, "name": "Old Unused Plan",
                          "reason": "no active users; hidden, not deleted"}],
        "dropped": [{"kind": "plugins", "source_count": 9,
                     "reason": "user decision: plugin rows dropped entirely",
                     "target_expected_count": 0}],
        "retention": {
            "stat_users": "2 months (original reset:log)",
            "stat_servers": "2 months (original reset:log)",
            "admin_audit_logs": "3 months (original reset:log)",
            "mail_logs": "full (original does not prune mail logs)",
            "server_machine_load_history":
                "full (original does not prune load history)",
        },
        # Cutoff = exported_at minus 2 months; fixture rows are newer.
        "retention_cutoffs": {"stat_users": 1_799_000_000 - 2 * 30 * 86400},
        "quarantine": {"file": None, "count": 0, "sha256": None},
    }
    (FIXTURE_DIR / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8", newline="\n")
    print(f"wrote fixture to {FIXTURE_DIR}")


if __name__ == "__main__":
    main()
