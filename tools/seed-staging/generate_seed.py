#!/usr/bin/env python3
"""Generate deterministic staging seed data for xboard-rust.

Outputs (next to this file):
  seed.sql     -- idempotent: deletes any previous seed run, then inserts
  cleanup.sql  -- deletes the seed run again (same predicates)

STAGING ONLY. Never run against the live PHP panel. Every seeded row is
marked so it can never be confused with real data:
  - user emails are testNN@example.com, remarks contain the test marker
  - plans are named test-plan-*, servers test-node-*
  - orders use trade_no TEST-*
  - audit-log rows carry request_data.seed = "staging-2026-12-08"
  - all IPs are TEST-NET documentation addresses (203.0.113.0/24,
    198.51.100.0/24) with illustrative regions attached

All timestamps are relative to the run time (UTC day boundaries), so a
re-run next week still seeds "the last 30 days ending today".

Tables that do not exist yet on the target (v2_user_login_log,
v2_subscribe_log, v2_subscribe_abuse -- built by other in-flight workers)
are skipped with a NOTICE; re-run the seed after those migrations land
to backfill them. The script never creates or alters tables.

Deterministic: random.seed is fixed, so every run produces the same data.
Test users share a RANDOM per-run password (M59; SEED_PASSWORD env
overrides) stored as legacy md5 (password_algo='md5'); the password
is written to seed-credentials.txt (0600, gitignored) next to this
script -- never commit it. The panel re-hashes to Argon2id
on first login, exactly like a migrated legacy account.
"""

import hashlib
import json
import os
import random
import secrets
import string
import uuid

random.seed(20261208)

GB = 1024 ** 3
SEED_MARKER = "staging-2026-12-08"
# M59: random per-run password (SEED_PASSWORD overrides).
TEST_PASSWORD = os.environ.get("SEED_PASSWORD") or "".join(
    secrets.choice(string.ascii_letters + string.digits) for _ in range(20)
)
PASSWORD_MD5 = hashlib.md5(TEST_PASSWORD.encode()).hexdigest()


def q(s):
    """Quote a SQL string literal."""
    return "'" + str(s).replace("'", "''") + "'"


def day_expr(days_ago):
    """UTC-midnight timestamptz expression, N days ago (0 = today UTC)."""
    return (
        "(date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'"
        f" - INTERVAL '{days_ago} days')"
    )


def hours_ago_expr(hours):
    return f"(now() - INTERVAL '{hours} hours')"


def user_id_expr(email):
    return f"(SELECT id FROM v2_user WHERE email = {q(email)})"


def plan_id_expr(name):
    return f"(SELECT id FROM v2_plan WHERE name = {q(name)})"


def server_id_expr(name):
    return f"(SELECT id FROM v2_server WHERE name = {q(name)})"


def jsonb(obj):
    return q(json.dumps(obj, ensure_ascii=False)) + "::jsonb"


PLANS = [
    {
        "name": "test-plan-basic",
        "transfer_gb": 100,
        "prices": {"month_price": 990, "quarter_price": 2690, "year_price": 9900},
        "speed_limit": 100,
        "device_limit": 3,
        "sort": 1,
    },
    {
        "name": "test-plan-standard",
        "transfer_gb": 500,
        "prices": {"month_price": 2990, "quarter_price": 7990, "year_price": 29900},
        "speed_limit": 300,
        "device_limit": 5,
        "sort": 2,
    },
    {
        "name": "test-plan-flagship",
        "transfer_gb": 2000,
        "prices": {"month_price": 5990, "quarter_price": 15900, "year_price": 59900},
        "speed_limit": 1000,
        "device_limit": 10,
        "sort": 3,
    },
]

SERVERS = [
    {"name": "test-node-japan01", "type": "vless", "host": "203.0.113.11"},
    {"name": "test-node-singapore02", "type": "vmess", "host": "203.0.113.12"},
    {"name": "test-node-usa03", "type": "trojan", "host": "203.0.113.13"},
]

# 20 test users: (days_ago_created, plan_index, traffic_weight, banned, expired)
# expired: None = lifetime, int = days from now, negative = already expired
USER_SPECS = [
    (0, 2, 1.00, False, 365),
    (0, 1, 1.00, False, 180),
    (1, 2, 1.00, False, 90),
    (1, 1, 0.45, False, 365),
    (2, 0, 0.45, False, 30),
    (3, 1, 0.45, False, None),
    (3, 0, 0.45, True, 60),
    (4, 2, 0.45, False, 365),
    (5, 1, 0.45, False, 90),
    (6, 0, 0.45, False, -5),
    (7, 1, 0.15, False, 180),
    (8, 0, 0.15, False, 30),
    (10, 2, 0.15, False, None),
    (12, 1, 0.15, False, 365),
    (14, 0, 0.15, True, 90),
    (16, 1, 0.15, False, 60),
    (18, 0, 0.15, False, -20),
    (21, 2, 0.15, False, None),
    (24, 1, 0.15, False, 365),
    (28, 0, 0.15, False, 180),
]

# test IPs (TEST-NET) and illustrative regions (Ip2Region simple() format)
REGIONS = [
    ("203.0.113.101", "China|0|Beijing|Beijing|Telecom"),
    ("203.0.113.102", "China|0|Shanghai|Shanghai|Unicom"),
    ("203.0.113.103", "China|0|Guangdong|Shenzhen|Telecom"),
    ("203.0.113.104", "China|0|Zhejiang|Hangzhou|Mobile"),
    ("203.0.113.105", "China|0|Sichuan|Chengdu|Telecom"),
    ("203.0.113.106", "USA|0|California|Los Angeles|Comcast"),
    ("203.0.113.107", "Japan|0|Tokyo|Tokyo|IIJ"),
]

UAS = {
    "clashmeta": "ClashMeta/1.19.0",
    "shadowrocket": "Shadowrocket/2.2.93",
    "surge": "Surge/5.9.0",
    "quantumultx": "Quantumult%20X/1.0.35",
    "v2rayng": "v2rayNG/1.9.0",
    "stash": "Stash/2.6.0",
    "singbox": "sing-box/1.12.0",
    "iphone_safari": "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Mobile/15E148 Safari/604.1",
    "win_chrome": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "mac_chrome": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "android_chrome": "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
}

# ---------------------------------------------------------------------------
# Generate users + daily traffic
# ---------------------------------------------------------------------------

users = []
for i, (created_days, plan_idx, weight, banned, expired) in enumerate(USER_SPECS, start=1):
    users.append(
        {
            "email": f"test{i:02d}@example.com",
            "plan": PLANS[plan_idx],
            "weight": weight,
            "banned": banned,
            "expired": expired,
            "created_days_ago": created_days,
            "uuid": str(uuid.uuid4()),
            "token": uuid.uuid4().hex,  # 32 hex chars, like random_hex_32()
            "u_total": 0,
            "d_total": 0,
        }
    )

DAYS = 30
user_daily = {}
for ui, u in enumerate(users):
    for day in range(DAYS):
        base_gb = u["weight"] * (6.0 + random.random() * 8.0)
        day_factor = 0.7 + random.random() * 0.6
        d_gb = base_gb * day_factor
        u_gb = d_gb * (0.05 + random.random() * 0.10)
        d_bytes = int(d_gb * GB)
        u_bytes = int(u_gb * GB)
        user_daily[(ui, day)] = (u_bytes, d_bytes)
        u["u_total"] += u_bytes
        u["d_total"] += d_bytes

server_daily = {}
server_base = [190.0, 105.0, 60.0]  # GB/day midpoints
for si in range(len(SERVERS)):
    for day in range(DAYS):
        d_gb = server_base[si] * (0.7 + random.random() * 0.6)
        u_gb = d_gb * (0.05 + random.random() * 0.06)
        server_daily[(si, day)] = (int(u_gb * GB), int(d_gb * GB))

server_totals = [
    (
        sum(server_daily[(si, d)][0] for d in range(DAYS)),
        sum(server_daily[(si, d)][1] for d in range(DAYS)),
    )
    for si in range(len(SERVERS))
]

# ---------------------------------------------------------------------------
# Generate orders (30 over the last 30 days; today >= 2, yesterday >= 1)
# ---------------------------------------------------------------------------

PERIOD_WEIGHTS = [("month_price", 0.60), ("quarter_price", 0.25), ("year_price", 0.15)]
PLAN_WEIGHTS = [0, 0, 1, 1, 2]

order_days = [0, 0, 1, 1, 2, 3, 4, 5, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 17, 18,
              19, 20, 21, 22, 24, 25, 26, 27, 28, 29]
assert len(order_days) == 30
orders = []
for n, days_ago in enumerate(order_days, start=1):
    plan_idx = random.choice(PLAN_WEIGHTS)
    plan = PLANS[plan_idx]
    r = random.random()
    period = "month_price"
    acc = 0.0
    for p, w in PERIOD_WEIGHTS:
        acc += w
        if r <= acc:
            period = p
            break
    user = random.choice(users)
    orders.append(
        {
            "n": n,
            "user_email": user["email"],
            "plan": plan,
            "period": period,
            "amount": plan["prices"][period],
            "days_ago": days_ago,
            "hours_ago": days_ago * 24 + random.randint(1, 23),
            "type": 1 if random.random() < 0.7 else 2,
        }
    )

stat_days = []
for day in range(DAYS):
    day_orders = [o for o in orders if o["days_ago"] == day]
    paid_total = sum(o["amount"] for o in day_orders)
    transfer = sum(
        user_daily[(ui, day)][0] + user_daily[(ui, day)][1]
        for ui in range(len(users))
    )
    register = sum(1 for u in users if u["created_days_ago"] == day)
    stat_days.append(
        {
            "day": day,
            "paid_total": paid_total,
            "paid_count": len(day_orders),
            "register": register,
            "transfer": transfer,
        }
    )

# ---------------------------------------------------------------------------
# Emit seed.sql
# ---------------------------------------------------------------------------

out = []
out.append("-- xboard-rust staging seed data (TEST DATA ONLY -- never run on production).")
out.append("-- Generated by tools/seed-staging/generate_seed.py (deterministic).")
out.append("-- Re-run to refresh; the script deletes its own previous run first.")
out.append("-- Cleanup: psql -f cleanup.sql (same directory).")
out.append("-- Tables missing on the target (login/subscribe logs) are skipped")
out.append("-- with a NOTICE; re-run after those migrations land to backfill.")
out.append("BEGIN;")
out.append("")

CLEANUP = []
CLEANUP.append("-- Delete this seed run (idempotent; safe to run on its own).")
# NOTE: the per-user log deletes MUST run before the v2_user delete
# below: they look up test-user ids from v2_user, so once the users are
# gone they match nothing and orphaned log rows pile up on every re-run
# (found 2026-12-08: 22 orphaned v2_subscribe_log rows after a re-seed).
CLEANUP.append("DO $$ BEGIN IF to_regclass('public.v2_subscribe_log') IS NOT NULL THEN DELETE FROM v2_subscribe_log WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%'); END IF; END $$;")
CLEANUP.append("DO $$ BEGIN IF to_regclass('public.v2_subscribe_abuse') IS NOT NULL THEN DELETE FROM v2_subscribe_abuse WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%'); END IF; END $$;")
CLEANUP.append("DO $$ BEGIN IF to_regclass('public.v2_user_login_log') IS NOT NULL THEN DELETE FROM v2_user_login_log WHERE email LIKE 'test%@example.com' AND (ip LIKE '203.0.113.%' OR ip LIKE '198.51.100.%'); END IF; END $$;")
CLEANUP.append("DELETE FROM v2_stat_user WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%');")
CLEANUP.append("DELETE FROM v2_stat_server WHERE server_id IN (SELECT id FROM v2_server WHERE name LIKE 'test-node-%' AND (host LIKE '203.0.113.%' OR host LIKE '198.51.100.%'));")
# F-M27: v2_stat daily rows are shared aggregates with no seed marker;
# the old cleanup deleted 35 days of REAL statistics. Never delete
# them: the seed INSERT uses ON CONFLICT DO NOTHING on the
# (record_type, record_at) unique key, so re-seeding cannot duplicate.
CLEANUP.append("-- v2_stat: intentionally NOT deleted (shared daily aggregates, no seed marker).")
CLEANUP.append("DELETE FROM v2_order WHERE trade_no LIKE 'TEST-%' AND user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%');")
CLEANUP.append("DELETE FROM v2_admin_audit_log WHERE request_data->>'seed' = 'staging-2026-12-08';")
CLEANUP.append("DELETE FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%';")
CLEANUP.append("DELETE FROM v2_server WHERE name LIKE 'test-node-%' AND (host LIKE '203.0.113.%' OR host LIKE '198.51.100.%');")
CLEANUP.append("DELETE FROM v2_plan WHERE name LIKE 'test-plan-%' AND content LIKE '[test data]%';")

out.append("-- 0. Remove any previous seed run (idempotency).")
out.extend(CLEANUP)
out.append("")

out.append("-- 1. Plans (3).")
vals = []
for p in PLANS:
    vals.append(
        "(" + ", ".join([
            q(p["name"]),
            str(p["transfer_gb"] * GB),
            jsonb(p["prices"]),
            "TRUE", "TRUE",
            str(p["speed_limit"]), str(p["device_limit"]),
            str(p["sort"]),
            q("[test data] seed plan, staging demo only"),
        ]) + ")"
    )
out.append(
    "INSERT INTO v2_plan (name, transfer_enable, prices, sell, show,"
    " speed_limit, device_limit, sort, content) VALUES\n"
    + ",\n".join(vals) + ";"
)
out.append("")

out.append("-- 2. Servers (3 test nodes, TEST-NET addresses, never routable).")
vals = []
for s in SERVERS:
    vals.append(
        "(" + ", ".join([
            q(s["type"]), q(s["name"]), q(s["host"]), q("443"), "443",
            q("{}") + "::jsonb", "TRUE", "TRUE", "1",
        ]) + ")"
    )
out.append(
    "INSERT INTO v2_server (\"type\", name, host, port, server_port,"
    " protocol_settings, show, enabled, sort) VALUES\n"
    + ",\n".join(vals) + ";"
)
out.append("")

out.append("-- 3. Users (20). Random per-run password (see seed-credentials.txt; legacy md5, re-hashed on first login).")
vals = []
for u in users:
    if u["expired"] is None:
        expired_sql = "NULL"
    else:
        expired_sql = hours_ago_expr(-u["expired"] * 24)
    created_hours = u["created_days_ago"] * 24 + random.randint(1, 20)
    online = u["email"] in ("test01@example.com", "test02@example.com", "test03@example.com")
    if online:
        t_sql = "now()"
        online_count = "2" if u["email"] == "test02@example.com" else "1"
    else:
        t_sql = hours_ago_expr(u["created_days_ago"] * 24 + random.randint(2, 40))
        online_count = "0"
    remarks = "[test data] test user" + (" (banned sample)" if u["banned"] else "")
    vals.append(
        "(" + ", ".join([
            q(u["email"]),
            q(PASSWORD_MD5),
            q("md5"),
            plan_id_expr(u["plan"]["name"]),
            str(u["plan"]["transfer_gb"] * GB),
            str(u["u_total"]), str(u["d_total"]),
            "TRUE" if u["banned"] else "FALSE",
            q(u["uuid"]),
            q(u["token"]),
            expired_sql,
            hours_ago_expr(created_hours),
            t_sql,
            online_count,
            q(remarks),
        ]) + ")"
    )
out.append(
    "INSERT INTO v2_user (email, password, password_algo, plan_id,"
    " transfer_enable, u, d, banned, uuid, token, expired_at, created_at,"
    " t, online_count, remarks) VALUES\n"
    + ",\n".join(vals) + ";"
)
out.append("")

out.append("-- 4. Orders (30, past 30 days, all completed).")
vals = []
for o in orders:
    vals.append(
        "(" + ", ".join([
            user_id_expr(o["user_email"]),
            plan_id_expr(o["plan"]["name"]),
            str(o["type"]),
            q(o["period"]),
            q(f"TEST-20261208-{o['n']:03d}"),
            str(o["amount"]),
            "3",
            hours_ago_expr(o["hours_ago"]),
            hours_ago_expr(o["hours_ago"]),
        ]) + ")"
    )
out.append(
    "INSERT INTO v2_order (user_id, plan_id, \"type\", period, trade_no,"
    " total_amount, status, paid_at, created_at) VALUES\n"
    + ",\n".join(vals) + ";"
)
out.append("")

out.append("-- 5. Daily stats (30 days) -- feeds the income trend chart.")
vals = []
for s in stat_days:
    vals.append(
        "(" + ", ".join([
            day_expr(s["day"]),
            q("d"),
            str(s["paid_count"]), str(s["paid_total"]),
            "0", "0",
            str(s["paid_count"]), str(s["paid_total"]),
            str(s["register"]), "0",
            str(s["transfer"]),
        ]) + ")"
    )
out.append(
    "INSERT INTO v2_stat (record_at, record_type, order_count, order_total,"
    " commission_count, commission_total, paid_count, paid_total,"
    " register_count, invite_count, transfer_used_total) VALUES\n"
    + ",\n".join(vals)
    + "\nON CONFLICT (record_type, record_at) DO NOTHING;"
)
out.append("")

out.append("-- 6. Per-user daily traffic (20 users x 30 days) -- feeds user ranking.")
vals = []
for ui, u in enumerate(users):
    for day in range(DAYS):
        ub, db = user_daily[(ui, day)]
        vals.append(
            f"({user_id_expr(u['email'])}, 10000, {ub}, {db}, 'd', {day_expr(day)})"
        )
out.append(
    "INSERT INTO v2_stat_user (user_id, server_rate_bps, u, d, record_type,"
    " record_at) VALUES\n" + ",\n".join(vals) + ";"
)
out.append("")

out.append("-- 7. Per-server daily traffic (3 servers x 30 days) -- feeds node ranking.")
vals = []
for si, s in enumerate(SERVERS):
    for day in range(DAYS):
        ub, db = server_daily[(si, day)]
        vals.append(
            f"({server_id_expr(s['name'])}, {q(s['type'])}, {ub}, {db}, 'd', {day_expr(day)})"
        )
out.append(
    "INSERT INTO v2_stat_server (server_id, server_type, u, d, record_type,"
    " record_at) VALUES\n" + ",\n".join(vals) + ";"
)
for si, s in enumerate(SERVERS):
    ub, db = server_totals[si]
    out.append(
        f"UPDATE v2_server SET u = {ub}, d = {db} WHERE name = {q(s['name'])};"
    )
out.append("")

out.append("-- 8. Admin audit logs (8) -- feeds the system-log page.")
audit_rows = [
    ("update_setting", "POST", "/api/v2/admin/system/updateSetting", "update site name", 6),
    ("create_plan", "POST", "/api/v2/admin/plan/save", "create test-plan-standard", 26),
    ("update_plan", "POST", "/api/v2/admin/plan/save", "adjust test-plan-basic price", 30),
    ("ban_user", "POST", "/api/v2/admin/user/ban", "ban test user test07", 50),
    ("create_server", "POST", "/api/v2/admin/server/save", "create test-node-japan01", 54),
    ("update_user", "POST", "/api/v2/admin/user/update", "change test03 plan", 72),
    ("reset_user_traffic", "POST", "/api/v2/admin/user/resetTraffic", "reset test05 traffic", 76),
    ("login", "POST", "/api/v1/passport/auth/login", "admin login", 96),
]
vals = []
for i, (action, method, uri, note, hours) in enumerate(audit_rows):
    data = {"seed": SEED_MARKER, "note": "[test data] " + note}
    vals.append(
        "(" + ", ".join([
            "(SELECT id FROM v2_user WHERE email = 'admin@example.com')",
            q(action), q(method), q(uri),
            jsonb(data),
            q(f"203.0.113.{201 + i}"),
            hours_ago_expr(hours),
        ]) + ")"
    )
out.append(
    "INSERT INTO v2_admin_audit_log (admin_id, action, method, uri,"
    " request_data, ip, created_at) VALUES\n" + ",\n".join(vals) + ";"
)
out.append("")

out.append("-- 9. User login logs (skipped with NOTICE if the table is not built yet).")
login_rows = [
    ("test01@example.com", True, "203.0.113.31", UAS["iphone_safari"], None, 2),
    ("test02@example.com", True, "203.0.113.32", UAS["win_chrome"], None, 5),
    ("test03@example.com", True, "198.51.100.21", UAS["mac_chrome"], None, 9),
    ("test05@example.com", False, "203.0.113.33", UAS["win_chrome"], "wrong password", 12),
    ("test99@example.com", False, "203.0.113.34", UAS["android_chrome"], "account does not exist", 15),
    ("test02@example.com", False, "198.51.100.22", UAS["win_chrome"], "wrong password", 20),
    ("test08@example.com", True, "203.0.113.35", UAS["android_chrome"], None, 26),
    ("test12@example.com", True, "203.0.113.36", UAS["mac_chrome"], None, 33),
    ("test04@example.com", True, "198.51.100.23", UAS["iphone_safari"], None, 40),
    ("test15@example.com", False, "203.0.113.37", UAS["win_chrome"], "account is banned", 47),
]
vals = []
for email, ok, ip, ua, reason, hours in login_rows:
    uid = user_id_expr(email) if email != "test99@example.com" else "NULL"
    vals.append(
        "(" + ", ".join([
            uid, q(email), q(ip), q(ua),
            "TRUE" if ok else "FALSE",
            q(reason) if reason else "NULL",
            hours_ago_expr(hours),
        ]) + ")"
    )
out.append("DO $$")
out.append("BEGIN")
out.append("  IF to_regclass('public.v2_user_login_log') IS NOT NULL THEN")
out.append("    BEGIN")
out.append(
    "      INSERT INTO v2_user_login_log (user_id, email, ip, user_agent,"
    " success, failure_reason, created_at) VALUES\n      "
    + ",\n      ".join(vals) + ";"
)
out.append(f"      RAISE NOTICE 'seed: v2_user_login_log +{len(vals)} rows';")
out.append("    EXCEPTION WHEN OTHERS THEN")
out.append("      RAISE NOTICE 'seed: SKIP v2_user_login_log (schema mismatch: %)', SQLERRM;")
out.append("    END;")
out.append("  ELSE")
out.append("    RAISE NOTICE 'seed: SKIP v2_user_login_log (table not present yet)';")
out.append("  END IF;")
out.append("END $$;")
out.append("")

out.append("-- 10. Subscribe pull logs + abuse sample (skipped if tables not built yet).")
sub_rows = []
for email, pulls in [
    ("test01@example.com", [(0, 2), (1, 1), (2, 3)]),
    ("test02@example.com", [(2, 4), (3, 8)]),
    ("test05@example.com", [(1, 6), (4, 30)]),
    ("test12@example.com", [(0, 3), (0, 26), (0, 50)]),
]:
    for ridx, hours in pulls:
        ip, region = REGIONS[ridx]
        sub_rows.append((email, ip, region, random.choice([UAS["clashmeta"], UAS["shadowrocket"], UAS["stash"]]), hours))
abuse_uas = [UAS["clashmeta"], UAS["shadowrocket"], UAS["surge"], UAS["quantumultx"],
             UAS["v2rayng"], UAS["stash"], UAS["singbox"]]
for ridx in range(7):
    ip, region = REGIONS[ridx]
    sub_rows.append(("test09@example.com", ip, region, abuse_uas[ridx], 2 + ridx * 2))
vals_with_token = []
vals_no_token = []
for email, ip, region, ua, hours in sub_rows:
    base = "(" + ", ".join([
        user_id_expr(email), q(ip), q(region), q(ua),
        hours_ago_expr(hours),
    ]) + ")"
    vals_no_token.append(base)
    vals_with_token.append(
        "(" + ", ".join([
            user_id_expr(email), q(ip), q(region), q(ua),
            q("testtoken"),  # token prefix only; full tokens are never logged
            hours_ago_expr(hours),
        ]) + ")"
    )
abuse_ips = [REGIONS[i][0] for i in range(7)]
abuse_details = [
    {"ip": REGIONS[i][0], "ip_region": REGIONS[i][1], "pull_count": 1,
     "last_pull": f"{2 + i * 2}h ago"}
    for i in range(7)
]
out.append("DO $$")
out.append("BEGIN")
out.append("  IF to_regclass('public.v2_subscribe_log') IS NOT NULL THEN")
out.append("    BEGIN")
out.append("      IF EXISTS (SELECT 1 FROM information_schema.columns WHERE table_name = 'v2_subscribe_log' AND column_name = 'token') THEN")
out.append(
    "        INSERT INTO v2_subscribe_log (user_id, ip, ip_region, user_agent,"
    " token, created_at) VALUES\n        " + ",\n        ".join(vals_with_token) + ";"
)
out.append("      ELSE")
out.append(
    "        INSERT INTO v2_subscribe_log (user_id, ip, ip_region, user_agent,"
    " created_at) VALUES\n        " + ",\n        ".join(vals_no_token) + ";"
)
out.append("      END IF;")
out.append(f"      RAISE NOTICE 'seed: v2_subscribe_log +{len(sub_rows)} rows';")
out.append("    EXCEPTION WHEN OTHERS THEN")
out.append("      RAISE NOTICE 'seed: SKIP v2_subscribe_log (schema mismatch: %)', SQLERRM;")
out.append("    END;")
out.append("  ELSE")
out.append("    RAISE NOTICE 'seed: SKIP v2_subscribe_log (table not present yet)';")
out.append("  END IF;")
out.append("  IF to_regclass('public.v2_subscribe_abuse') IS NOT NULL THEN")
out.append("    BEGIN")
out.append(
    "      INSERT INTO v2_subscribe_abuse (user_id, unique_ip_count, ip_list,"
    " action_taken, details, created_at) VALUES ("
    + ", ".join([
        user_id_expr("test09@example.com"),
        "7",
        jsonb(abuse_ips),
        q("alert_only"),
        jsonb(abuse_details),
        hours_ago_expr(1),
    ]) + ");"
)
out.append("      RAISE NOTICE 'seed: v2_subscribe_abuse +1 row (test09, alert_only)';")
out.append("    EXCEPTION WHEN OTHERS THEN")
out.append("      RAISE NOTICE 'seed: SKIP v2_subscribe_abuse (schema mismatch: %)', SQLERRM;")
out.append("    END;")
out.append("  ELSE")
out.append("    RAISE NOTICE 'seed: SKIP v2_subscribe_abuse (table not present yet)';")
out.append("  END IF;")
out.append("END $$;")
out.append("")
out.append("COMMIT;")
out.append("")
out.append("SELECT 'seed done' AS result;")

seed_sql = "\n".join(out) + "\n"
cleanup_sql = "\n".join(
    ["-- xboard-rust staging seed cleanup (see generate_seed.py).", "BEGIN;"]
    + CLEANUP
    + ["COMMIT;", "", "SELECT 'cleanup done' AS result;", ""]
)

with open("seed.sql", "w", encoding="utf-8") as f:
    f.write(seed_sql)
# M59: credentials file 0600 (gitignored), never printed to stdout logs.
_fd = os.open("seed-credentials.txt", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
with os.fdopen(_fd, "w", encoding="utf-8") as f:
    f.write("staging seed test users: test01..test20@example.com\n")
    f.write(f"password: {TEST_PASSWORD}\n")
os.chmod("seed-credentials.txt", 0o600)
with open("cleanup.sql", "w", encoding="utf-8") as f:
    f.write(cleanup_sql)

print(f"users={len(users)} orders={len(orders)} stat_days={len(stat_days)}")
print(f"stat_user_rows={len(users) * DAYS} stat_server_rows={len(SERVERS) * DAYS}")
print(f"audit_rows={len(audit_rows)} login_rows={len(login_rows)} subscribe_rows={len(sub_rows)} abuse_rows=1")
print(f"today_income_cents={sum(o['amount'] for o in orders if o['days_ago'] == 0)}")
print(f"month_income_cents={sum(o['amount'] for o in orders if o['days_ago'] <= 7)}")
