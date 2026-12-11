#!/usr/bin/env python3
"""Tests for verify.py against the synthetic fixture + SQLite stand-in.

What this proves:
  - the verifier passes a consistent synthetic bundle + target;
  - it FAILS (exit 1) when the target is tampered: money drift, a changed
    field (hash mismatch), a deleted row (count mismatch), an orphan order
    not pointing at the sentinel, a hidden plan made visible, a missing
    sentinel plan;
  - it FAILS when a bundle file is tampered (manifest SHA-256 mismatch);
  - it FAILS when a manifest declares a sentinel id other than the
    contract constant 0 -- even with no target (--bundle-only);
  - it PASSES --bundle-only on a bundle the real exporter emits
    (exporter-v2 manifest shape), including empty kinds;
  - retention cutoffs derive correctly from the exporter's `retention`
    day counts + `exported_at`;
  - the v1 single-file bundle path works end to end.

What this does NOT prove (marked UNVERIFIED in the report; needs staging
Postgres): the psql adapter SQL, sequence state, TIMESTAMPTZ conversion,
jsonb canonicalization, and Postgres-only constraints. The SQLite
stand-in stores timestamps as INTEGER unix seconds, JSON as TEXT, bools
as INTEGER 0/1 -- the same values the bundle carries.

Run:  python3 -m unittest test_verify -v
"""
import io
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify  # noqa: E402
from verify import KIND_SPECS  # noqa: E402

HERE = Path(__file__).resolve().parent
FIXTURE = HERE / "fixtures" / "good"

# Minimal SQLite DDL: same table/column names as the Postgres schema, only
# the columns the verifier reads.
DDL = {
    "v2_settings": "CREATE TABLE v2_settings (name TEXT PRIMARY KEY, value TEXT)",
    "v2_server_group": (
        "CREATE TABLE v2_server_group (id INTEGER PRIMARY KEY, name TEXT, "
        "created_at INTEGER, updated_at INTEGER)"),
    "v2_plan": (
        "CREATE TABLE v2_plan (id INTEGER PRIMARY KEY, group_id INTEGER, "
        "transfer_enable INTEGER, name TEXT, prices TEXT, sell INTEGER, "
        "speed_limit INTEGER, device_limit INTEGER, show INTEGER, sort INTEGER, "
        "renew INTEGER, content TEXT, tags TEXT, reset_traffic_method INTEGER, "
        "capacity_limit INTEGER, created_at INTEGER, updated_at INTEGER)"),
    "v2_server": (
        "CREATE TABLE v2_server (id INTEGER PRIMARY KEY, type TEXT, code TEXT, "
        "parent_id INTEGER, machine_id INTEGER, group_ids TEXT, route_ids TEXT, "
        "name TEXT, rate_bps INTEGER, rate_time_enable INTEGER, "
        "rate_time_ranges TEXT, transfer_enable INTEGER, u INTEGER, d INTEGER, "
        "tags TEXT, excludes TEXT, ips TEXT, host TEXT, port TEXT, "
        "server_port INTEGER, protocol_settings TEXT, custom_outbounds TEXT, "
        "custom_routes TEXT, cert_config TEXT, show INTEGER, enabled INTEGER, "
        "sort INTEGER, created_at INTEGER, updated_at INTEGER)"),
    "v2_user": (
        "CREATE TABLE v2_user (id INTEGER PRIMARY KEY, invite_user_id INTEGER, "
        "parent_id INTEGER, telegram_id INTEGER, email TEXT, password TEXT, "
        "password_algo TEXT, password_salt TEXT, balance INTEGER, "
        "commission_balance INTEGER, discount INTEGER, commission_type INTEGER, "
        "commission_rate INTEGER, commission_auto_check INTEGER, t INTEGER, "
        "u INTEGER, d INTEGER, transfer_enable INTEGER, banned INTEGER, "
        "is_admin INTEGER, is_staff INTEGER, last_login_at INTEGER, "
        "last_login_ip TEXT, uuid TEXT, token TEXT, group_id INTEGER, "
        "plan_id INTEGER, speed_limit INTEGER, device_limit INTEGER, "
        "online_count INTEGER, remind_expire INTEGER, remind_traffic INTEGER, "
        "expired_at INTEGER, next_reset_at INTEGER, last_reset_at INTEGER, "
        "reset_count INTEGER, remarks TEXT, created_at INTEGER, "
        "updated_at INTEGER)"),
    "v2_order": (
        "CREATE TABLE v2_order (id INTEGER PRIMARY KEY, invite_user_id INTEGER, "
        "user_id INTEGER, plan_id INTEGER, coupon_id INTEGER, payment_id INTEGER, "
        "type INTEGER, period TEXT, trade_no TEXT, callback_no TEXT, "
        "total_amount INTEGER, handling_amount INTEGER, discount_amount INTEGER, "
        "surplus_amount INTEGER, surplus_credit INTEGER, balance_amount INTEGER, "
        "surplus_order_ids TEXT, status INTEGER, commission_status INTEGER, "
        "commission_balance INTEGER, actual_commission_balance INTEGER, "
        "paid_at INTEGER, created_at INTEGER, updated_at INTEGER)"),
    "v2_stat_user": (
        "CREATE TABLE v2_stat_user (id INTEGER PRIMARY KEY, user_id INTEGER, "
        "server_rate_bps INTEGER, u INTEGER, d INTEGER, record_type TEXT, "
        "record_at INTEGER, created_at INTEGER, updated_at INTEGER)"),
    "v2_stat_server": (
        "CREATE TABLE v2_stat_server (id INTEGER PRIMARY KEY, server_id INTEGER, "
        "server_type TEXT, u INTEGER, d INTEGER, record_type TEXT, "
        "record_at INTEGER, created_at INTEGER, updated_at INTEGER)"),
    "v2_plugins": (
        "CREATE TABLE v2_plugins (id INTEGER PRIMARY KEY, name TEXT, "
        "code TEXT)"),
    "v2_server_machine_load_history": (
        "CREATE TABLE v2_server_machine_load_history "
        "(id INTEGER PRIMARY KEY, machine_id INTEGER, "
        "recorded_at INTEGER)"),
    "v2_admin_audit_log": (
        "CREATE TABLE v2_admin_audit_log "
        "(id INTEGER PRIMARY KEY, admin_id INTEGER, created_at INTEGER)"),
    # Referenced by orders only via DANGLING_OK (verify.py): the
    # stand-in carries no payment/coupon rows, so row_exists() returns
    # False for a dangling FK instead of raising "no such table".
    "v2_payment": "CREATE TABLE v2_payment (id INTEGER PRIMARY KEY)",
    "v2_coupon": "CREATE TABLE v2_coupon (id INTEGER PRIMARY KEY)",
}


def _to_sqlite_value(value, typ):
    if value is None:
        return None
    if typ == "bool":
        return 1 if value else 0
    if typ == "json":
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    return value


def load_fixture_into_sqlite(db_path, fixture_dir=FIXTURE):
    """Load a fixture bundle into a fresh SQLite DB the way the importer
    would: v1 kinds through the importer transforms, v2 JSONL rows as-is."""
    _version, _manifest, kinds, _info = verify.load_bundle(Path(fixture_dir))
    conn = sqlite3.connect(db_path)
    for table, ddl in DDL.items():
        conn.execute(ddl)
    # R-M5: the Phase 0 migration seeds exactly these 8 builtin plugin
    # rows on every fresh target DB; the stand-in must carry them or
    # `dropped.plugins.builtins` fails on a correct import.
    for i, code in enumerate(verify.BUILTIN_PLUGIN_CODES, start=1):
        conn.execute(
            "INSERT INTO v2_plugins (id, name, code) VALUES (?, ?, ?)",
            (i, code, code))
    # One recent load-history row so the retention check has a target
    # row to compare (the fixture bundle carries no such kind).
    conn.execute(
        "INSERT INTO v2_server_machine_load_history "
        "(id, machine_id, recorded_at) VALUES (1, 1, 1799000000)")
    # One recent audit-log row, same reason.
    conn.execute(
        "INSERT INTO v2_admin_audit_log (id, admin_id, created_at) "
        "VALUES (1, 1, 1799000000)")
    for kind, rows in kinds.items():
        if rows is None:
            continue
        spec = KIND_SPECS[kind]
        table = spec["table"]
        fields = spec["fields"]
        cols = [c for _n, c, _t in fields]
        # Users/orders/stat rows carry extra columns (password/uuid/token)
        # the verifier excludes from hashes; store them too when the
        # table has the column.
        extra = []
        if kind == "users":
            extra = [("password", "str"), ("password_algo", "str"),
                     ("password_salt", "str"), ("uuid", "str"),
                     ("token", "str")]
        for row in rows:
            values = {}
            for name, col, typ in fields:
                values[col] = _to_sqlite_value(row.get(name), typ)
            for name, typ in extra:
                values[name] = _to_sqlite_value(row.get(name), typ)
            # Settings rows are keyed by name; the id column is 'name'.
            names = list(values.keys())
            placeholders = ", ".join("?" * len(names))
            conn.execute(
                f'INSERT INTO "{table}" ({", ".join(chr(34) + n + chr(34) for n in names)}) '
                f"VALUES ({placeholders})",
                [values[n] for n in names])
    conn.commit()
    conn.close()


TYPEMAP = {"int": "INTEGER", "ts": "INTEGER", "bool": "INTEGER",
           "str": "TEXT", "json": "TEXT"}


def load_full_standin(db_path, bundle_dir):
    """Create a SQLite stand-in with a table per KIND_SPECS (all fields)
    and load a bundle dir into it. Unlike load_fixture_into_sqlite
    (minimal DDL for the good fixture only), this works for any
    exporter-produced bundle, whose manifest lists every kind, even
    empty ones — so the verifier's check_kind fetches every kind's
    table and the stand-in must have them all. Mirrors the scratch
    load_standin.py harness (minus the importer nulling emulation,
    which callers apply explicitly)."""
    _version, _manifest, kinds, _info = verify.load_bundle(Path(bundle_dir))
    conn = sqlite3.connect(db_path)
    for kind, spec in KIND_SPECS.items():
        table = spec["table"]
        cols = []
        for _name, col, typ in spec["fields"]:
            decl = TYPEMAP[typ]
            if spec["id_col"] == col and typ == "int":
                decl += " PRIMARY KEY"
            if spec["id_col"] == col and kind == "settings":
                decl = "TEXT PRIMARY KEY"
            cols.append(f'"{col}" {decl}')
        if kind == "users":
            for extra in ("password", "password_algo", "password_salt",
                          "uuid", "token"):
                cols.append(f'"{extra}" TEXT')
        conn.execute(f'CREATE TABLE "{table}" ({", ".join(cols)})')
    conn.execute('CREATE TABLE "v2_plugins" '
                 '(id INTEGER PRIMARY KEY, name TEXT, code TEXT)')
    for i, code in enumerate(verify.BUILTIN_PLUGIN_CODES, start=1):
        conn.execute(
            "INSERT INTO v2_plugins (id, name, code) VALUES (?, ?, ?)",
            (i, code, code))
    # No seeded load-history / audit rows: the bundles under test carry
    # no such kinds and use keep-all retention, so a seeded row would
    # only break the count/hash/FK checks (it has no bundle counterpart
    # and references ids the bundle does not contain).
    for kind, rows in kinds.items():
        if rows is None:
            continue
        spec = KIND_SPECS[kind]
        table = spec["table"]
        fields = spec["fields"]
        extra = []
        if kind == "users":
            extra = [("password", "str"), ("password_algo", "str"),
                     ("password_salt", "str"), ("uuid", "str"),
                     ("token", "str")]
        for row in rows:
            values = {}
            for name, col, typ in fields:
                values[col] = _to_sqlite_value(row.get(name), typ)
            for name, typ in extra:
                values[name] = _to_sqlite_value(row.get(name), typ)
            names = list(values.keys())
            placeholders = ", ".join("?" * len(names))
            conn.execute(
                f'INSERT INTO "{table}" ({", ".join(chr(34) + n + chr(34) for n in names)}) '
                f"VALUES ({placeholders})",
                [values[n] for n in names])
    conn.commit()
    conn.close()


def run_verify(bundle, db_path=None, bundle_only=False, extra_args=None):
    argv = ["--bundle", str(bundle), "--target", "sqlite"]
    if db_path is not None:
        argv += ["--sqlite-db", str(db_path)]
    if bundle_only:
        argv += ["--bundle-only"]
    if extra_args:
        argv += extra_args
    buf = io.StringIO()
    with redirect_stdout(buf):
        code = verify.main(argv)
    return code, buf.getvalue()


class VerifyTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="verify-test-"))
        self.db = self.tmp / "target.db"
        load_fixture_into_sqlite(self.db)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_bundle_only_passes(self):
        code, out = run_verify(FIXTURE, bundle_only=True)
        self.assertEqual(code, 0, out)
        self.assertIn("PASS", out)

    def test_full_pass_against_sqlite_standin(self):
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 0, out)
        self.assertIn("PASS", out)
        self.assertIn("UNVERIFIED without real Postgres", out)
        # Spot-check that the substantive checks ran and passed.
        for needle in ("users.hash.bundle_vs_target",
                       "orders.money.total_amount",
                       "sentinel.orders_remapped",
                       "hidden_plans.hidden",
                       "dropped.plugins",
                       "retention.stat_users"):
            self.assertIn(needle, out, out)

    def test_money_drift_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("UPDATE v2_order SET total_amount = total_amount + 1 "
                     "WHERE id = 1000")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] orders.money.total_amount", out)

    def test_hash_mismatch_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("UPDATE v2_user SET remarks = 'tampered' WHERE id = 100")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] users.hash.bundle_vs_target", out)

    def test_count_mismatch_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("DELETE FROM v2_order WHERE id = 1002")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] orders.counts.bundle_vs_target", out)

    def test_sentinel_order_wrong_plan_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("UPDATE v2_order SET plan_id = 10 WHERE id = 1003")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] sentinel.orders_remapped", out)

    def test_hidden_plan_visible_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("UPDATE v2_plan SET show = 1 WHERE id = 11")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] hidden_plans.hidden", out)

    def test_missing_sentinel_plan_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("DELETE FROM v2_plan WHERE id = 0")
        conn.execute("UPDATE v2_order SET plan_id = 10 WHERE id = 1003")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] sentinel.plan.exists", out)

    def test_dropped_plugin_row_fails(self):
        # R-M5: a row whose code is outside the 8 builtins is a legacy
        # plugin row and must FAIL `dropped.plugins.legacy` — while the
        # 8 builtin seed rows themselves are expected present.
        conn = sqlite3.connect(self.db)
        conn.execute("INSERT INTO v2_plugins (id, name, code) "
                     "VALUES (9, 'stray', 'stray')")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] dropped.plugins.legacy", out)

    def test_dropped_missing_builtin_plugin_fails(self):
        # R-M5: a missing builtin seed row FAILs
        # `dropped.plugins.builtins` — the 8 are expected present on a
        # fresh target DB.
        conn = sqlite3.connect(self.db)
        conn.execute("DELETE FROM v2_plugins WHERE code = 'stripe'")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] dropped.plugins.builtins", out)

    def test_fk_violation_fails(self):
        conn = sqlite3.connect(self.db)
        conn.execute("UPDATE v2_order SET user_id = 9999 WHERE id = 1000")
        conn.commit()
        conn.close()
        code, out = run_verify(FIXTURE, self.db)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] fk.v2_order.user_id", out)

    def test_manifest_sha_mismatch_fails(self):
        tampered = self.tmp / "bundle-tampered"
        shutil.copytree(FIXTURE, tampered)
        p = tampered / "orders.jsonl"
        text = p.read_text(encoding="utf-8")
        p.write_text(text.replace('"total_amount": 1000',
                                 '"total_amount": 1001', 1),
                     encoding="utf-8")
        code, out = run_verify(tampered, bundle_only=True)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] manifest.orders.sha256", out)

    def test_sentinel_declaration_wrong_id_fails(self):
        # A manifest declaring any sentinel id other than the contract
        # constant 0 must fail loudly -- even in --bundle-only mode, with
        # no target involved.
        tampered = self.tmp / "bundle-bad-sentinel"
        shutil.copytree(FIXTURE, tampered)
        manifest_path = tampered / "manifest.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        manifest["sentinel_plan"]["id"] = 12345
        manifest_path.write_text(json.dumps(manifest, ensure_ascii=False),
                                 encoding="utf-8")
        code, out = run_verify(tampered, bundle_only=True)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] sentinel.plan.id", out)

    def test_bundle_only_passes_on_real_exporter_bundle(self):
        # WS2 Step 2c alignment: the verifier must PASS --bundle-only on
        # a bundle the real exporter actually emits (exporter-v2 manifest
        # shape: top-level files[], per-kind exported/files, quarantine
        # files, orphans.orders_missing_plan). This is the regression
        # test for the `admin_audit_logs has no file` failure: the
        # exporter emits an entry (files: []) for every kind, including
        # empty ones.
        import subprocess
        fixtures_dir = HERE / "tests" / "fixtures"
        dump = self.tmp / "dump.sql"
        dump.write_text("\n".join(
            (fixtures_dir / name).read_text(encoding="utf-8")
            for name in ("v1_kinds.sql", "orders.sql", "stats.sql")),
            encoding="utf-8")
        out_dir = self.tmp / "bundle"
        proc = subprocess.run(
            [sys.executable, str(HERE / "export_mysql.py"),
             "--dump", str(dump), "--out", str(out_dir), "--no-archive",
             "--chunk-rows", "2",
             "--stat-days", "0", "--audit-log-days", "0",
             "--mail-log-days", "0", "--load-history-days", "0"],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("self-check: OK", proc.stdout)
        code, out = run_verify(out_dir, bundle_only=True)
        self.assertEqual(code, 0, out)
        self.assertIn("PASS", out)
        self.assertNotIn("[FAIL]", out)
        for needle in ("manifest.shape",
                       "exporter-v2",
                       "manifest.users.sha256",
                       "users.counts.manifest_vs_bundle",
                       "orders.tallies",
                       "machine_load_history.counts.manifest_vs_bundle",
                       "manifest.quarantine.count"):
            self.assertIn(needle, out, out)

    def test_retention_derived_from_exported_at(self):
        # No explicit cutoffs: derive the ONE canonical rule from
        # exported_at (R-M10) — stat 2 calendar months, audit 3
        # calendar months, load history 24h, minus the one-hour grace.
        # The fixture's stat_users rows (record_at == exported_at)
        # must pass; the seeded load-history row is recent too.
        manifest = json.loads((FIXTURE / "manifest.json").read_text(
            encoding="utf-8"))
        manifest.pop("retention_cutoffs", None)
        manifest["retention"] = {"stat_users": "2 months (original)",
                                 "admin_audit_logs": "3 months (original)"}
        manifest["exported_at"] = 1_799_000_000
        v = verify.Verifier(target=verify.SqliteTarget(str(self.db)))
        cutoffs = v._retention_cutoffs(manifest)
        self.assertEqual(cutoffs["stat_users"],
                         verify.sub_months(1_799_000_000, 2)
                         - verify.RETENTION_GRACE_SECONDS)
        self.assertEqual(cutoffs["stat_servers"],
                         verify.sub_months(1_799_000_000, 2)
                         - verify.RETENTION_GRACE_SECONDS)
        self.assertEqual(cutoffs["admin_audit_logs"],
                         verify.sub_months(1_799_000_000, 3)
                         - verify.RETENTION_GRACE_SECONDS)
        self.assertEqual(cutoffs["machine_load_history"],
                         1_799_000_000 - 86400
                         - verify.RETENTION_GRACE_SECONDS)
        v.check_retention(manifest)
        names = {c["name"]: c["status"] for c in v.checks}
        self.assertEqual(names.get("retention.stat_users"), "pass", v.checks)
        self.assertEqual(names.get("retention.stat_servers"), "pass", v.checks)
        self.assertEqual(names.get("retention.admin_audit_logs"),
                         "pass", v.checks)
        self.assertEqual(names.get("retention.machine_load_history"),
                         "pass", v.checks)

    def test_sub_months_uses_shanghai_wall_clock(self):
        # Same rule as the exporter: month math on the Asia/Shanghai
        # wall clock. Shanghai 2026-03-31 02:00 - 1 month is Shanghai
        # 2026-02-28 02:00 (the old UTC basis gave Mar 1 02:00 Shanghai).
        from datetime import datetime
        from zoneinfo import ZoneInfo
        sh = ZoneInfo("Asia/Shanghai")

        def shanghai_epoch(y, mo, d, h=2):
            return int(datetime(y, mo, d, h, tzinfo=sh).timestamp())

        self.assertEqual(verify.sub_months(shanghai_epoch(2026, 3, 31), 1),
                         shanghai_epoch(2026, 2, 28))

    def test_retention_explicit_cutoffs_win(self):
        # Explicit `retention_cutoffs` are consumed verbatim (no grace,
        # no derivation): a cutoff later than the oldest retained row
        # FAILs, an earlier one passes.
        manifest = json.loads((FIXTURE / "manifest.json").read_text(
            encoding="utf-8"))
        manifest["retention_cutoffs"] = {"stat_users": 1_799_000_001}
        v = verify.Verifier(target=verify.SqliteTarget(str(self.db)))
        v.check_retention(manifest)
        names = {c["name"]: c["status"] for c in v.checks}
        self.assertEqual(names.get("retention.stat_users"), "fail", v.checks)
        manifest["retention_cutoffs"] = {"stat_users": 1_799_000_000}
        v = verify.Verifier(target=verify.SqliteTarget(str(self.db)))
        v.check_retention(manifest)
        names = {c["name"]: c["status"] for c in v.checks}
        self.assertEqual(names.get("retention.stat_users"), "pass", v.checks)

    def test_psql_dsn_password_not_on_argv(self):
        # R-M13: the password travels via PGPASSWORD, never argv.
        # subprocess.run is stubbed — no real psql runs.
        seen = {}

        class FakeProc:
            returncode = 0
            stdout = "1\n"
            stderr = ""

        def fake_run(argv, **kwargs):
            seen["argv"] = list(argv)
            seen["env"] = dict(kwargs.get("env") or {})
            return FakeProc()

        from unittest import mock
        orig_run = verify.subprocess.run
        verify.subprocess.run = fake_run
        try:
            with mock.patch.dict(os.environ, {}, clear=True):
                target = verify.PsqlTarget(
                    "postgresql://readonly:s3cret-pw@db.example.com:5432"
                    "/xboard?sslmode=require")
                self.assertEqual(target.count("v2_user"), 1)
                argv = seen["argv"]
                self.assertNotIn("s3cret-pw", " ".join(argv))
                self.assertEqual(seen["env"].get("PGPASSWORD"), "s3cret-pw")
                self.assertIn("sslmode=require", argv[1])
                self.assertIn("readonly@", argv[1])
                # Passwordless DSN: no PGPASSWORD is added.
                target = verify.PsqlTarget(
                    "postgresql://readonly@db.example.com:5432/xboard")
                self.assertEqual(target.count("v2_user"), 1)
                self.assertNotIn("PGPASSWORD", seen["env"])
                # Keyword=value DSN: password stripped the same way.
                target = verify.PsqlTarget(
                    "host=db.example.com dbname=xboard user=readonly "
                    "password=s3cret-kw")
                self.assertEqual(target.count("v2_user"), 1)
                self.assertNotIn("s3cret-kw", " ".join(seen["argv"]))
                self.assertEqual(seen["env"].get("PGPASSWORD"), "s3cret-kw")
        finally:
            verify.subprocess.run = orig_run

    def test_v1_single_file_bundle(self):
        v1 = self.tmp / "bundle-v1.json"
        src = json.loads((FIXTURE / "bundle.json").read_text(encoding="utf-8"))
        src["users"] = [json.loads(line)
                        for line in (FIXTURE / "users.jsonl").read_text(
                            encoding="utf-8").splitlines()]
        src["orders"] = [json.loads(line)
                         for line in (FIXTURE / "orders.jsonl").read_text(
                             encoding="utf-8").splitlines()]
        v1.write_text(json.dumps(src, ensure_ascii=False), encoding="utf-8")
        # The v1 loader treats orders as an unknown kind for hash purposes
        # only if the spec lacks it -- orders IS in the spec, but the v1
        # bundle has no manifest, so hashes compare bundle-vs-target.
        code, out = run_verify(v1, self.db)
        self.assertEqual(code, 0, out)


# ---------------------------------------------------------------------------
# Blocker fixes (comparison 2026-12-10: blockers 1/5 + admin override)
# ---------------------------------------------------------------------------

class TestBlockerFixesVerify(unittest.TestCase):
    """Verifier checks added for the converter fixes, exercised end to
    end: the real exporter produces the bundle, the SQLite stand-in
    plays the importer (with its documented nulling emulation)."""
    EXPORTER = HERE / "export_mysql.py"
    RETENTION_ALL = ["--mail-log-days", "0", "--stat-days", "0",
                     "--audit-log-days", "0", "--load-history-days", "0"]

    PLAN_PRICES_DUMP = """
CREATE TABLE `v2_server_group` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_group` (`id`, `name`, `created_at`, `updated_at`) VALUES
(1,'A',1700000000,1700000000);
CREATE TABLE `v2_plan` (
  `id` int NOT NULL AUTO_INCREMENT,
  `group_id` int NOT NULL,
  `transfer_enable` int NOT NULL,
  `name` varchar(255) NOT NULL,
  `prices` text DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_plan` (`id`, `group_id`, `transfer_enable`, `name`, `prices`, `created_at`, `updated_at`) VALUES
(1,1,100,'p1','{"monthly":"8","quarterly":"24","half_yearly":"48","yearly":"96","reset_traffic":"8"}',1700000000,1700000000),
(2,1,100,'p2','{"onetime":"49.9","monthly":null}',1700000000,1700000000),
(3,1,100,'p3',NULL,1700000000,1700000000);
"""

    ORDERS_DUMP = """
CREATE TABLE `v2_server_group` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_group` (`id`, `name`, `created_at`, `updated_at`) VALUES
(1,'A',1700000000,1700000000);
CREATE TABLE `v2_plan` (
  `id` int NOT NULL AUTO_INCREMENT,
  `group_id` int NOT NULL,
  `transfer_enable` int NOT NULL,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_plan` (`id`, `group_id`, `transfer_enable`, `name`, `created_at`, `updated_at`) VALUES
(10,1,100,'Monthly',1700000000,1700000000);
CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `email` varchar(64) NOT NULL,
  `password` varchar(255) NOT NULL,
  `uuid` varchar(36) DEFAULT NULL,
  `is_admin` tinyint(1) NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `email`, `password`, `uuid`, `is_admin`, `created_at`, `updated_at`) VALUES
(100,'alice@example.com','5d41402abc4b2a76b9719d911017c592','11111111-1111-4111-8111-111111111111',0,1700000000,1700000000);
CREATE TABLE `v2_order` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `plan_id` int NOT NULL,
  `coupon_id` int DEFAULT NULL,
  `payment_id` int DEFAULT NULL,
  `type` int NOT NULL,
  `period` varchar(32) DEFAULT NULL,
  `trade_no` varchar(64) DEFAULT NULL,
  `callback_no` varchar(128) DEFAULT NULL,
  `total_amount` int NOT NULL,
  `handling_amount` int NOT NULL,
  `discount_amount` int NOT NULL,
  `surplus_amount` int NOT NULL,
  `surplus_credit` int DEFAULT NULL,
  `refund_amount` int DEFAULT NULL,
  `balance_amount` int NOT NULL,
  `surplus_order_ids` json DEFAULT NULL,
  `status` int NOT NULL,
  `commission_status` int NOT NULL,
  `commission_balance` int NOT NULL,
  `actual_commission_balance` int DEFAULT NULL,
  `paid_at` int DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_order` (`id`, `user_id`, `plan_id`, `coupon_id`, `payment_id`, `type`, `period`, `trade_no`, `callback_no`, `total_amount`, `handling_amount`, `discount_amount`, `surplus_amount`, `surplus_credit`, `refund_amount`, `balance_amount`, `surplus_order_ids`, `status`, `commission_status`, `commission_balance`, `actual_commission_balance`, `paid_at`, `created_at`, `updated_at`) VALUES
(1000,100,10,NULL,NULL,1,'monthly','T1000',NULL,1000,0,0,0,NULL,500,0,NULL,3,0,0,NULL,1700000100,1700000000,1700000000),
(1001,100,10,888,999,1,'monthly','T1001','manual_operation-dup-1001',2000,0,0,0,0,NULL,0,NULL,3,0,0,NULL,1700000100,1700000000,1700000000);
"""

    ADMIN_OVERRIDE_DUMP = """
CREATE TABLE `v2_server_group` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_group` (`id`, `name`, `created_at`, `updated_at`) VALUES
(1,'A',1700000000,1700000000);
CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `email` varchar(64) NOT NULL,
  `password` varchar(255) NOT NULL,
  `is_admin` tinyint(1) NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `email`, `password`, `is_admin`, `created_at`, `updated_at`) VALUES
(5,'old-admin@example.com','5d41402abc4b2a76b9719d911017c592',1,1700000000,1700000000),
(9,'second-admin@example.com','5d41402abc4b2a76b9719d911017c592',1,1700000000,1700000000),
(10,'user@example.com','5d41402abc4b2a76b9719d911017c592',0,1700000000,1700000000);
"""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="verify-blocker-"))
        self.db = self.tmp / "target.db"

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def export_bundle(self, dump_text, extra_args=None, out_name="bundle"):
        dump = self.tmp / "dump.sql"
        dump.write_text(dump_text, encoding="utf-8")
        out = self.tmp / out_name
        cmd = [sys.executable, str(self.EXPORTER), "--dump", str(dump),
               "--out", str(out), "--no-archive"] + self.RETENTION_ALL
        if extra_args:
            cmd += extra_args
        proc = subprocess.run(cmd, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("self-check: OK", proc.stdout)
        return out

    def load_bundle_into_sqlite(self, bundle):
        load_full_standin(self.db, bundle)

    def _edit_manifest(self, bundle, mutate):
        mpath = bundle / "manifest.json"
        manifest = json.loads(mpath.read_text(encoding="utf-8"))
        mutate(manifest)
        mpath.write_text(json.dumps(manifest, ensure_ascii=False),
                         encoding="utf-8")

    def test_plans_money_source_pass(self):
        """Blocker-1: a bundle whose prices match the manifest source
        sums passes --bundle-only, with the per-period source checks."""
        bundle = self.export_bundle(self.PLAN_PRICES_DUMP)
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 0, out)
        for period in ("monthly", "quarterly", "half_yearly", "yearly",
                       "onetime", "reset_traffic"):
            self.assertIn(f"[PASS] plans.money.prices.{period}.source",
                          out, out)

    def test_plans_money_source_fails_when_bundle_zero(self):
        """Blocker-1: the source check FAILS (not skips) when the
        manifest declares source prices the bundle does not carry —
        the blind spot where a lost price passed vacuously as 0 == 0."""
        bundle = self.export_bundle(self.PLAN_PRICES_DUMP)
        self._edit_manifest(
            bundle,
            lambda m: m["kinds"]["plans"]["source_money"].__setitem__(
                "prices.monthly", 999999))
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] plans.money.prices.monthly.source", out)

    def test_plans_money_source_unparseable_fails(self):
        """Blocker-1: a manifest declaring unparseable source price
        values FAILs the source_unparseable check."""
        bundle = self.export_bundle(self.PLAN_PRICES_DUMP)
        self._edit_manifest(
            bundle,
            lambda m: m["kinds"]["plans"].__setitem__(
                "source_money_unparseable", 1))
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] plans.money.source_unparseable", out)

    def _load_orders_with_importer_emulation(self):
        """Load ORDERS_DUMP into the stand-in the way the importer
        would: dangling coupon/payment -> NULL, manual callback -> NULL,
        and surplus_credit <- refund_amount (the stand-in loader also
        canonicalizes refund_amount via load_bundle, so the UPDATE is
        belt-and-braces)."""
        bundle = self.export_bundle(self.ORDERS_DUMP)
        self.load_bundle_into_sqlite(bundle)
        conn = sqlite3.connect(self.db)
        conn.execute("UPDATE v2_order SET payment_id = NULL, "
                     "coupon_id = NULL, callback_no = NULL WHERE id = 1001")
        conn.execute("UPDATE v2_order SET surplus_credit = 500 "
                     "WHERE id = 1000")
        conn.commit()
        conn.close()
        return bundle

    def test_orders_importer_emulation_pass(self):
        """Blocker-5 (option b) + refund canonicalization: with the
        importer's documented nulling/crediting, the order chunk hash
        and money checks pass against the stand-in."""
        bundle = self._load_orders_with_importer_emulation()
        code, out = run_verify(bundle, self.db)
        self.assertEqual(code, 0, out)
        self.assertIn("[PASS] orders.hash.bundle_vs_target", out)
        self.assertIn("[PASS] orders.money.surplus_credit", out)

    def test_orders_refund_amount_canonicalized(self):
        """refund_amount canonicalization (load_bundle): an order whose
        surplus_credit is NULL but refund_amount is set loads with
        surplus_credit == refund_amount, so the hash + money checks
        cover the value. The raw bundle file still carries the alias
        separately (surplus_credit NULL, refund_amount set)."""
        bundle = self.export_bundle(self.ORDERS_DUMP)
        _ver, _manifest, kinds, _info = verify.load_bundle(bundle)
        row = {r["id"]: r for r in kinds["orders"]}[1000]
        self.assertEqual(row["surplus_credit"], 500)
        raw = [json.loads(line) for line in
               (bundle / "orders.000001.jsonl").read_text(
                   encoding="utf-8").splitlines()]
        raw1000 = {r["id"]: r for r in raw}[1000]
        self.assertIsNone(raw1000["surplus_credit"])
        self.assertEqual(raw1000["refund_amount"], 500)

    def test_admin_override_pass(self):
        """Admin override: the bundle carries the overridden admin
        (new email + bcrypt cost-10 hash) and verification passes."""
        try:
            import bcrypt  # noqa: F401
        except ImportError:
            self.skipTest("bcrypt not installed")
        bundle = self.export_bundle(
            self.ADMIN_OVERRIDE_DUMP,
            extra_args=["--override-admin-email", "admin@example.com",
                        "--override-admin-password", "TestAdminPass123!"])
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 0, out)
        self.assertIn("[PASS] admin_override.bundle.email", out)
        self.assertIn("[PASS] admin_override.bundle.password_format", out)

    def test_admin_override_wrong_email_fails(self):
        """Admin override: a manifest whose declared new email does not
        match the bundle admin FAILs the email check."""
        try:
            import bcrypt  # noqa: F401
        except ImportError:
            self.skipTest("bcrypt not installed")
        bundle = self.export_bundle(
            self.ADMIN_OVERRIDE_DUMP,
            extra_args=["--override-admin-email", "admin@example.com",
                        "--override-admin-password", "TestAdminPass123!"])
        self._edit_manifest(
            bundle,
            lambda m: m["admin_override"].__setitem__(
                "new_email", "wrong@example.com"))
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] admin_override.bundle.email", out)

    STAT_USERS_DUMP = """
CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `email` varchar(64) NOT NULL,
  `password` varchar(255) NOT NULL,
  `is_admin` tinyint(1) NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `email`, `password`, `is_admin`, `created_at`, `updated_at`) VALUES
(10,'user@example.com','5d41402abc4b2a76b9719d911017c592',0,1700000000,1700000000);
CREATE TABLE `v2_stat_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `server_rate` decimal(10,2) NOT NULL,
  `u` bigint NOT NULL,
  `d` bigint NOT NULL,
  `record_type` char(2) NOT NULL,
  `record_at` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_stat_user` (`id`, `user_id`, `server_rate`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(1,10,1.00,100,200,'d',1700000000,1700000000,1700000000),
(2,10,1.00,300,400,'d',1700000000,1700000000,1700000000);
"""

    def test_stat_users_aggregation_pass(self):
        """Blocker-2 (user decision 2026-12-10, option (a)): a bundle
        whose two same-group stat rows were folded into one passes
        --bundle-only, with the aggregation totals check."""
        bundle = self.export_bundle(self.STAT_USERS_DUMP)
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 0, out)
        self.assertIn("[PASS] stat_users.aggregation", out)
        self.assertIn("[PASS] stat_users.tallies", out)

    def test_stat_users_aggregation_tampered_fails(self):
        """Blocker-2: a manifest whose declared aggregation totals do
        not match the bundle rows FAILs the aggregation check."""
        bundle = self.export_bundle(self.STAT_USERS_DUMP)
        self._edit_manifest(
            bundle,
            lambda m: m["kinds"]["stat_users"]["aggregation"].__setitem__(
                "input_u", 999999))
        code, out = run_verify(bundle, bundle_only=True)
        self.assertEqual(code, 1, out)
        self.assertIn("[FAIL] stat_users.aggregation", out)


if __name__ == "__main__":
    unittest.main()
