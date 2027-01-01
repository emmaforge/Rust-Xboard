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
import base64
import io
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify  # noqa: E402
from verify import KIND_SPECS  # noqa: E402

HERE = Path(__file__).resolve().parent
FIXTURE = HERE / "fixtures" / "good"

# Minimal SQLite DDL: same table/column names as the Postgres schema, only
# the columns the verifier reads.
DDL = {
    "v2_settings": "CREATE TABLE v2_settings (name TEXT PRIMARY KEY, value TEXT, \"group\" TEXT, type TEXT)",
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
        "online_count INTEGER, last_online_at INTEGER, "
        "remind_expire INTEGER, remind_traffic INTEGER, "
        "expired_at INTEGER, next_reset_at INTEGER, last_reset_at INTEGER, "
        "reset_count INTEGER, remarks TEXT, balance_debt INTEGER, "
        "commission_debt INTEGER, traffic_remainder_u INTEGER, "
        "traffic_remainder_d INTEGER, online_count_version INTEGER, "
        "created_at INTEGER, "
        "updated_at INTEGER)"),
    "v2_order": (
        "CREATE TABLE v2_order (id INTEGER PRIMARY KEY, invite_user_id INTEGER, "
        "user_id INTEGER, plan_id INTEGER, coupon_id INTEGER, payment_id INTEGER, "
        "type INTEGER, period TEXT, trade_no TEXT, callback_no TEXT, "
        "total_amount INTEGER, handling_amount INTEGER, discount_amount INTEGER, "
        "surplus_amount INTEGER, surplus_credit INTEGER, balance_amount INTEGER, "
        "surplus_order_ids TEXT, status INTEGER, commission_status INTEGER, "
        "commission_balance INTEGER, actual_commission_balance INTEGER, "
        "manual_paid INTEGER, coupon_limit_deducted INTEGER, "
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


class TestGeneratedImportRows(unittest.TestCase):
    # Synthetic shape of CoreContext's generated setting.
    PATH = "admin-" + "aZ09" * 4
    SENTINEL_CONTENT = "该套餐在原面板已删除；此为迁移占位套餐，不可售卖、不可见。"

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="verify-generated-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.bundle = self.tmp / "bundle"
        self.db = self.tmp / "target.db"

    def export_and_import_standin(self, source_setting=None, *, generated=True):
        fixtures = HERE / "tests" / "fixtures"
        dump = self.tmp / "dump.sql"
        text = "\n".join((fixtures / name).read_text(encoding="utf-8")
                         for name in ("v1_kinds.sql", "payments_coupons.sql",
                                      "orders.sql"))
        source_keys = ((source_setting,) if isinstance(source_setting, str)
                       else source_setting or ())
        for row_id, key in enumerate(source_keys, 9):
            text += ("\nINSERT INTO `v2_settings` (`id`, `name`, `value`) "
                     f"VALUES ({row_id}, '{key}', '{self.PATH}');\n")
        dump.write_text(text, encoding="utf-8")
        proc = subprocess.run(
            [sys.executable, str(HERE / "export_mysql.py"), "--dump", str(dump),
             "--out", str(self.bundle), "--no-archive", "--chunk-rows", "2",
             "--stat-days", "0", "--audit-log-days", "0",
             "--mail-log-days", "0", "--load-history-days", "0"],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("self-check: OK", proc.stdout)
        _, manifest, rows, _ = verify.load_bundle(self.bundle)
        self.assertEqual(manifest["orphans"]["orders_missing_plan"],
                         [{"order_id": 101, "missing_plan_id": 999}])
        self.assertNotIn(0, {r["id"] for r in rows["plans"]})
        load_full_standin(self.db, self.bundle)
        with sqlite3.connect(self.db) as conn:
            conn.execute("""INSERT INTO v2_plan
                (id, transfer_enable, name, prices, sell, show, renew,
                 content, tags, created_at, updated_at)
                VALUES (0, 0, '已删除套餐', '{}', 0, 0, 0, ?, '[]', ?, ?)""",
                         (self.SENTINEL_CONTENT, 1798765200, 1798765200))
            conn.execute("UPDATE v2_order SET plan_id=0 WHERE id=101")
            conn.execute("UPDATE v2_order SET coupon_id=NULL, payment_id=NULL "
                         "WHERE id=106")
            conn.execute("UPDATE v2_order SET invite_user_id=NULL, payment_id=NULL "
                         "WHERE id=107")
            conn.execute("UPDATE v2_server SET machine_id=NULL WHERE id=3")
            if generated:
                conn.execute("INSERT INTO v2_settings (name, value) VALUES (?, ?)",
                             ("secure_path", self.PATH))

    def assert_no_admin_path(self, *outputs, path=None):
        value = self.PATH if path is None else path
        for output in outputs:
            self.assertFalse(value in output, "admin path leaked")
            self.assertFalse(base64.b64encode(value.encode()).decode() in output,
                             "encoded admin path leaked")

    def assert_verification(self, exit_code, *checks):
        report = self.tmp / "report.json"
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            code, out = run_verify(self.bundle, self.db, extra_args=["--out", str(report)])
        self.assert_no_admin_path(out, stderr.getvalue(), report.read_text(encoding="utf-8"))
        self.assertEqual(code, exit_code, out)
        for check in checks:
            self.assertIn(check, out)
        return out

    def mutate_target(self, *statements):
        with sqlite3.connect(self.db) as conn:
            for statement in statements:
                if isinstance(statement, str):
                    conn.execute(statement)
                else:
                    conn.execute(*statement)

    def mutate_manifest(self, orphans):
        path = self.bundle / "manifest.json"
        manifest = json.loads(path.read_text(encoding="utf-8"))
        manifest["orphans"]["orders_missing_plan"] = orphans
        path.write_text(json.dumps(manifest), encoding="utf-8")

    def test_exporter_bundle_matches_the_imported_target(self):
        self.export_and_import_standin()
        out = self.assert_verification(
            0, "[PASS] sentinel.plan.import_fields", "import_sentinel=1",
            "generated_secure_path=1")
        for check in ("orders.hash.bundle_vs_target",
                      "plans.counts.bundle_vs_target",
                      "settings.counts.bundle_vs_target",
                      "settings.hash.bundle_vs_target"):
            with self.subTest(check=check):
                self.assertNotIn(f"[FAIL] {check}", out)
                self.assertIn(f"[PASS] {check}", out)
        with sqlite3.connect(self.db) as conn:
            for kind, table, adjustment in (
                    ("plans", "v2_plan", "import_sentinel=1"),
                    ("settings", "v2_settings", "generated_secure_path=1")):
                actual = conn.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
                self.assertIn(f"[PASS] {kind}.counts.bundle_vs_target -- "
                              f"bundle_rows={actual - 1} target={actual} {adjustment}", out)

    def test_missing_duplicate_and_forged_orphan_declarations_fail(self):
        self.export_and_import_standin()
        valid = {"order_id": 101, "missing_plan_id": 999}
        for entries, failed_check in (
                ([], "sentinel.orphans.source"),
                ([valid, valid], "sentinel.orphan.entry"),
                ([valid, dict(valid, missing_plan_id=998)], "sentinel.orphan.entry"),
                ([dict(valid, order_id=100)], "sentinel.orphans.source"),
                ([dict(valid, order_id=99999)], "sentinel.orphans.source"),
                ([dict(valid, missing_plan_id=998)], "sentinel.orphans.source"),
                ([dict(valid, missing_plan_id=1)], "sentinel.orphans.source"),
                ([dict(valid, missing_plan_id=None)], "sentinel.orphan.entry")):
            with self.subTest(entries=entries):
                self.mutate_manifest(entries)
                self.assert_verification(1, f"[FAIL] {failed_check}",
                                         "[FAIL] orders.hash.bundle_vs_target",
                                         "[FAIL] plans.counts.bundle_vs_target")

    def test_conflicting_original_plan_aliases_fail_closed(self):
        self.export_and_import_standin()
        self.mutate_manifest([{"order_id": 101, "missing_plan_id": 999,
                               "old_plan_id": 998}])
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            code, out = run_verify(self.bundle, self.db)
        self.assertEqual(code, 2, out)
        self.assertIn("conflicting original plans", stderr.getvalue())
        self.assert_no_admin_path(out, stderr.getvalue())

    def test_wrong_target_mapping_and_undeclared_target_order_fail(self):
        self.export_and_import_standin()
        self.mutate_target("UPDATE v2_order SET plan_id=1 WHERE id=101")
        self.assert_verification(1, "[FAIL] sentinel.orders_remapped",
                                 "[FAIL] sentinel.orders_count")
        self.mutate_target("UPDATE v2_order SET plan_id=0 WHERE id IN (100, 101)")
        self.assert_verification(1, "[FAIL] sentinel.orders_count",
                                 "[FAIL] orders.hash.bundle_vs_target")

    def test_original_plan_present_in_target_is_rejected(self):
        self.export_and_import_standin()
        self.mutate_target("INSERT INTO v2_plan (id, name) VALUES (999, 'Extra')")
        self.assert_verification(1, "[FAIL] sentinel.orphan.101.old_plan",
                                 "[FAIL] orders.hash.bundle_vs_target")

    def test_forged_placeholder_fields_are_not_ignored(self):
        self.export_and_import_standin()
        original_db = self.tmp / "original.db"
        shutil.copyfile(self.db, original_db)
        for field, value in (("show", None), ("sell", 1), ("name", "Fake"),
                             ("group_id", 1), ("transfer_enable", 128),
                             ("prices", '{"monthly":0}'), ("prices", '[]'),
                             ("renew", 1), ("content", "Different"),
                             ("tags", '{}'), ("speed_limit", 1),
                             ("device_limit", 1), ("sort", 0),
                             ("reset_traffic_method", 0), ("capacity_limit", 0),
                             ("created_at", None), ("updated_at", 1798765201)):
            with self.subTest(field=field, value=value):
                shutil.copyfile(original_db, self.db)
                self.mutate_target((f"UPDATE v2_plan SET {field}=? WHERE id=0", (value,)))
                self.assert_verification(1, "[FAIL] sentinel.plan.",
                                         "[FAIL] plans.counts.bundle_vs_target")

    def test_placeholder_cannot_replace_a_business_plan(self):
        self.export_and_import_standin()
        self.mutate_target("DELETE FROM v2_plan WHERE id=3")
        self.assert_verification(1, "[FAIL] plans.counts.bundle_vs_target",
                                 "[FAIL] plans.hash.bundle_vs_target")
        self.mutate_target("INSERT INTO v2_plan (id, name) VALUES (888, 'Extra')")
        self.assert_verification(1, "[PASS] plans.counts.bundle_vs_target",
                                 "[FAIL] plans.hash.bundle_vs_target")

    def test_verified_placeholder_is_excluded_inside_a_plan_chunk(self):
        self.export_and_import_standin()
        _, manifest, rows, _ = verify.load_bundle(self.bundle)
        self.mutate_target("UPDATE v2_plan SET id=-3 WHERE id=3")
        source_plans = [dict(r, id=-3) if r["id"] == 3 else r for r in rows["plans"]]
        target = verify.SqliteTarget(self.db)
        self.addCleanup(target.close)
        verifier = verify.Verifier(target)
        verifier.check_sentinel(manifest, dict(rows, plans=source_plans))
        verifier.check_kind("plans", source_plans)
        self.assertFalse(verifier.failed)
        checks = {c["name"]: c for c in verifier.checks}
        self.assertIn("import_sentinel=1", checks["plans.counts.bundle_vs_target"]["detail"])
        self.assertEqual(checks["plans.hash.bundle_vs_target.chunk -3..2"]["status"], "pass")
        verifier.check_sentinel(None)
        verifier.check_kind("plans", source_plans)
        self.assertTrue(any(c["name"] == "plans.counts.bundle_vs_target"
                            for c in verifier.failed))

    def test_order_projection_does_not_mask_other_columns(self):
        self.export_and_import_standin()
        self.mutate_target("UPDATE v2_order SET total_amount=total_amount+1 WHERE id=101")
        self.assert_verification(1, "[PASS] sentinel.orders_remapped",
                                 "[FAIL] orders.hash.bundle_vs_target",
                                 "[FAIL] orders.money.total_amount")

    def test_source_entry_keys_are_compared_without_an_allowance(self):
        for source_key in ("secure_path", "frontend_admin_path", " Frontend_Admin_Path "):
            with self.subTest(source_key=source_key):
                self.export_and_import_standin(source_key, generated=False)
                out = self.assert_verification(0, "[PASS] settings.hash.bundle_vs_target")
                self.assertNotIn("generated_secure_path=1", out)
                if source_key == "secure_path":
                    self.mutate_target(("UPDATE v2_settings SET value=? "
                                        "WHERE name='secure_path'", (self.PATH.upper(),)))
                else:
                    self.mutate_target(("INSERT INTO v2_settings (name, value) VALUES (?, ?)",
                                        ("secure_path", self.PATH)))
                self.assert_verification(1, "[FAIL] settings.hash.bundle_vs_target")
                self.db.unlink()
                shutil.rmtree(self.bundle)

    def test_both_source_entry_keys_are_still_compared(self):
        self.export_and_import_standin(("secure_path", "frontend_admin_path"),
                                        generated=False)
        self.assert_verification(0, "[PASS] settings.hash.bundle_vs_target")
        self.mutate_target("DELETE FROM v2_settings WHERE name='frontend_admin_path'")
        self.assert_verification(1, "[FAIL] settings.counts.bundle_vs_target",
                                 "[FAIL] settings.hash.bundle_vs_target")

    def test_settings_allowance_requires_exact_key_set(self):
        self.export_and_import_standin()
        self.mutate_target("INSERT INTO v2_settings (name, value) VALUES ('extra', 'extra')")
        self.assert_verification(1, "[FAIL] settings.counts.bundle_vs_target",
                                 "[FAIL] settings.hash.bundle_vs_target")
        self.mutate_target("DELETE FROM v2_settings WHERE name='app_name'")
        self.assert_verification(1, "[FAIL] settings.counts.bundle_vs_target",
                                 "[FAIL] settings.hash.bundle_vs_target")
        self.mutate_target("DELETE FROM v2_settings WHERE name='extra'")
        self.assert_verification(1, "[PASS] settings.counts.bundle_vs_target",
                                 "[FAIL] settings.hash.bundle_vs_target")

    def test_invalid_generated_setting_value_or_metadata_fails(self):
        self.export_and_import_standin()
        for column, value in (("value", None), ("value", ""), ("value", r"\N"),
                              ("value", self.PATH[:-1]), ("value", self.PATH + "\n"),
                              ("value", self.PATH + "0"), ("value", self.PATH[:-1] + "é"),
                              ("value", self.PATH.upper()), ("value", json.dumps(self.PATH)),
                              ('"group"', ""), ('"group"', r"\N"), ('"group"', "null"),
                              ('"type"', "string"), ('"type"', r"\N")):
            with self.subTest(column=column, case=len(value) if value else value):
                self.mutate_target(('UPDATE v2_settings SET value=?, "group"=NULL, "type"=NULL '
                                    "WHERE name='secure_path'", (self.PATH,)))
                self.mutate_target((f"UPDATE v2_settings SET {column}=? "
                                    "WHERE name='secure_path'", (value,)))
                self.assert_verification(1, "[FAIL] settings.counts.bundle_vs_target",
                                         "[FAIL] settings.hash.bundle_vs_target")
                if column == "value" and value and len(value) >= 10:
                    self.assert_no_admin_path(
                        (self.tmp / "report.json").read_text(encoding="utf-8"), path=value)

    def test_other_setting_values_remain_in_the_hash(self):
        self.export_and_import_standin()
        self.mutate_target("UPDATE v2_settings SET value='changed' WHERE name <> 'secure_path'")
        self.assert_verification(1, "[PASS] settings.counts.bundle_vs_target",
                                 "[FAIL] settings.hash.bundle_vs_target")

    def test_generated_setting_with_an_empty_source_kind(self):
        self.export_and_import_standin()
        self.mutate_target("DELETE FROM v2_settings WHERE name <> 'secure_path'")
        target = verify.SqliteTarget(self.db)
        self.addCleanup(target.close)
        verifier = verify.Verifier(target)
        verifier.check_kind("settings", [])
        self.assertFalse(verifier.failed)
        self.assertEqual(verifier.checks[0]["detail"],
                         "bundle_rows=0 target=1 generated_secure_path=1")
        self.assertEqual(verifier.checks[1]["detail"], "0 rows")

    def test_manifest_cannot_report_settings_as_money(self):
        # The first setting is the one reached by the old money loop.
        self.export_and_import_standin("aa_private_setting", generated=False)
        path = self.bundle / "manifest.json"
        manifest = json.loads(path.read_text(encoding="utf-8"))
        manifest["kinds"]["settings"]["money_columns"] = ["value"]
        path.write_text(json.dumps(manifest), encoding="utf-8")
        for bundle_only in (True, False):
            with self.subTest(bundle_only=bundle_only):
                stderr = io.StringIO()
                report = self.tmp / "report.json"
                with redirect_stderr(stderr):
                    code, out = run_verify(
                        self.bundle, self.db, bundle_only=bundle_only,
                        extra_args=["--out", str(report)])
                self.assert_no_admin_path(
                    out, stderr.getvalue(), report.read_text(encoding="utf-8"))
                self.assertEqual(code, 1, out)
                self.assertIn("[FAIL] settings.money_columns", out)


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
        # Round-29 D29-P2-4: derive importer rule from
        # exported_at — stat_users 7 DAYS, stat_servers 2
        # calendar months, audit 3 months, load 24h, NO grace.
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
                         1_799_000_000 - 7 * 86400)
        self.assertEqual(cutoffs["stat_servers"],
                         verify.sub_months(1_799_000_000, 2))
        self.assertEqual(cutoffs["admin_audit_logs"],
                         verify.sub_months(1_799_000_000, 3))
        self.assertEqual(cutoffs["machine_load_history"],
                         1_799_000_000 - 86400)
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
        # R-M13/D-M46: connection parameters travel via PG* env vars,
        # never argv; queries run in one persistent READ ONLY
        # transaction session. subprocess.Popen is stubbed.
        import io
        seen = {}

        class FakeStdin(io.StringIO):
            def write(self, text):
                seen.setdefault("stdin", []).append(text)
                return len(text)

        class FakeProc:
            def __init__(self):
                self.stdin = FakeStdin()
                marker = verify.PsqlTarget._MARKER
                # BEGIN, SET LOCAL, then the COUNT query.
                self.stdout = io.StringIO(
                    f"{marker}\n{marker}\n1\n{marker}\n")
            def poll(self):
                return None

        def fake_popen(argv, **kwargs):
            seen["argv"] = list(argv)
            seen["env"] = dict(kwargs.get("env") or {})
            seen["stdin"] = []
            return FakeProc()

        from unittest import mock
        with mock.patch.object(verify.subprocess, "Popen", fake_popen):
            with mock.patch.dict(os.environ, {}, clear=True):
                target = verify.PsqlTarget(
                    "postgresql://readonly:s3cret-pw@db.example.com:5432"
                    "/xboard?sslmode=require")
                self.assertEqual(target.count("v2_user"), 1)
                argv = seen["argv"]
                self.assertNotIn("s3cret-pw", " ".join(argv))
                self.assertNotIn("readonly", " ".join(argv))
                self.assertEqual(seen["env"].get("PGPASSWORD"), "s3cret-pw")
                self.assertEqual(seen["env"].get("PGUSER"), "readonly")
                self.assertEqual(seen["env"].get("PGSSLMODE"), "require")
                self.assertIn("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
                              "".join(seen["stdin"]))
                # Passwordless DSN: no PGPASSWORD is added.
                target = verify.PsqlTarget(
                    "postgresql://readonly@db.example.com:5432/xboard")
                self.assertEqual(target.count("v2_user"), 1)
                self.assertNotIn("PGPASSWORD", seen["env"])
                # Keyword=value DSN: password via env the same way.
                target = verify.PsqlTarget(
                    "host=db.example.com dbname=xboard user=readonly "
                    "password=s3cret-kw")
                self.assertEqual(target.count("v2_user"), 1)
                self.assertNotIn("s3cret-kw", " ".join(seen["argv"]))
                self.assertEqual(seen["env"].get("PGPASSWORD"), "s3cret-kw")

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


class TestRound2R4Verify(unittest.TestCase):
    """Round-2 R4 verify contract: unambiguous canon, strict money,
    manifest field-set floor."""

    def test_canon_row_unambiguous(self):
        fields = [("a", "a", "str"), ("b", "b", "str")]
        self.assertNotEqual(
            verify.canon_row({"a": "x|y", "b": "z"}, fields),
            verify.canon_row({"a": "x", "b": "y|z"}, fields))
        self.assertNotEqual(
            verify.canon_row({"a": None, "b": "z"}, fields),
            verify.canon_row({"a": r"\N", "b": "z"}, fields))
        self.assertNotEqual(
            verify.canon_row({"a": "x\ny", "b": "z"}, fields),
            verify.canon_row({"a": "x", "b": "y\nz"}, fields))

    def test_money_sum_strict(self):
        with self.assertRaises(ValueError):
            verify.bundle_money_sum("users", [{"balance": 10.5}], "balance")
        with self.assertRaises(ValueError):
            verify.bundle_money_sum("users", [{"balance": True}], "balance")
        self.assertEqual(
            verify.bundle_money_sum("users", [{"balance": 10}, {}],
                                    "balance"), 10)

    def test_round8_sixth_face_transforms(self):
        # Chunked users scrub (telegram/discount/commission).
        rows = verify._normalize_v2_rows("users", [
            {"telegram_id": 0, "discount": 250, "commission_rate": -5},
            {"telegram_id": -9, "discount": 10, "commission_rate": 20},
        ])
        self.assertIsNone(rows[0]["telegram_id"])
        self.assertEqual(rows[0]["discount"], 100)
        self.assertEqual(rows[0]["commission_rate"], 0)
        self.assertIsNone(rows[1]["telegram_id"])
        # Payments percent-only mirror.
        rows = verify._normalize_v2_rows("payments", [
            {"handling_fee_percent": 2.5},
            {"handling_fee_percent_bps": 99999},
        ])
        self.assertEqual(rows[0]["handling_fee_percent_bps"], 250)
        self.assertEqual(rows[1]["handling_fee_percent_bps"], 10000)
        # Protected settings trim+lower.
        self.assertTrue(verify._is_protected_setting(" Admin_Two_Factor_Enabled "))
        self.assertTrue(verify._is_protected_setting("UPDATE.repo"))
        self.assertFalse(verify._is_protected_setting("app_name"))

    def test_round10_verify_mirrors(self):
        # Payment: unknown driver trim+truncate+disable, enable
        # missing -> False, Stripe JPY / missing keys force-disable.
        rows = verify._normalize_v2_rows("payments", [
            {"payment": "  WeirdDriverNameThatIsFarTooLong12345  ",
             "enable": True, "config": {}},
            {"payment": "Stripe", "config": {"currency": "JPY"}},
            {"payment": "Stripe", "enable": True,
             "config": {"currency": "USD"}},
            {"payment": "EPay", "enable": True,
             "config": {"url": "https://pay.example.com", "pid": 123,
                        "key": "k"}},
        ])
        self.assertEqual(len(rows[0]["payment"]), 32)
        self.assertFalse(rows[0]["enable"])
        self.assertFalse(rows[1]["enable"])
        self.assertFalse(rows[2]["enable"])
        self.assertTrue(rows[3]["enable"])
        # Coupon invalid -> hidden, percent clamped.
        rows = verify._normalize_v2_rows("coupons", [
            {"type": 2, "value": 150, "show": True},
            {"type": 1, "value": -5, "show": True},
            {"type": 2, "value": 50, "show": True,
             "started_at": 200, "ended_at": 100},
        ])
        self.assertEqual(rows[0]["value"], 100)
        self.assertFalse(rows[0]["show"])
        self.assertFalse(rows[1]["show"])
        self.assertFalse(rows[2]["show"])
        # Gift integer normalization + settings float encoding.
        out = verify._mirror_gift_integers(
            {"rewards": {"balance": "100", "plan_ids": ["1", 2.0]}})
        self.assertEqual(out["rewards"]["balance"], 100)
        self.assertEqual(out["rewards"]["plan_ids"], [1, 2])
        with self.assertRaises(verify.BundleError):
            verify._mirror_gift_integers({"balance": 1.5})
        self.assertEqual(verify.encode_setting_value(1.0), "1.0")
        self.assertEqual(verify.encode_setting_value(1.5), "1.5")
        self.assertEqual(verify.encode_setting_value(2), "2")


    def test_round11_mirrors(self):
        # D11-P2-1: gift invalid -> disabled; status de_bool forms.
        rows = verify._normalize_v2_rows("gift_card_templates", [
            {"type": 1, "status": "false",
             "rewards": {"balance": 100}},
            {"type": 1, "rewards": {"balance": -5}},
            {"type": 2, "status": 1, "rewards": {"plan_id": 3}},
            {"type": 1, "status": "yes",
             "rewards": {"balance": 100},
             "conditions": {"require_active_plan": "yes"}},
        ])
        self.assertFalse(rows[0]["status"])   # de_bool "false"
        self.assertFalse(rows[1]["status"])   # invalid rewards
        self.assertFalse(rows[2]["status"])   # plan w/o validity
        self.assertFalse(rows[3]["status"])   # dirty bool condition
        rows = verify._normalize_v2_rows("gift_card_templates", [
            {"type": 1, "rewards": {"balance": 100}}])
        self.assertTrue(rows[0]["status"])    # absent -> enabled
        # D11-P2-2: coupon null window end imports as NOW().
        rows = verify._normalize_v2_rows("coupons", [
            {"type": 1, "value": 100, "show": True,
             "started_at": None, "ended_at": 100},
            {"type": 1, "value": 100, "show": True,
             "started_at": 9999999999, "ended_at": None},
            {"type": 1, "value": 100, "show": True,
             "started_at": None, "ended_at": 9999999999},
        ])
        self.assertFalse(rows[0]["show"])
        self.assertFalse(rows[1]["show"])
        self.assertTrue(rows[2]["show"])
        # D11-P2-3: user negative limits scrub (chunked path).
        rows = verify._normalize_v2_rows("users", [
            {"speed_limit": -1, "device_limit": 0}])
        self.assertIsNone(rows[0]["speed_limit"])
        self.assertEqual(rows[0]["device_limit"], 0)
        # D observation: ryu float layout + strict gift integers.
        self.assertEqual(verify.encode_setting_value(1e-7), "1e-7")
        self.assertEqual(verify.encode_setting_value(1e16), "1e16")
        self.assertEqual(verify.encode_setting_value(-0.0), "-0.0")
        self.assertEqual(verify.encode_setting_value(0.00001), "0.00001")
        for bad in ("1_000", "99999999999999999999"):
            with self.assertRaises(verify.BundleError):
                verify._mirror_gift_integers({"balance": bad})
        # D observation: coupon_limit_deducted derivation.
        kinds = {"coupons": [{"id": 1, "limit_use": 5},
                             {"id": 2, "limit_use": None}],
                 "orders": [{"coupon_id": 1, "status": 0},
                            {"coupon_id": 2, "status": 0},
                            {"coupon_id": 1, "status": 3}]}
        verify._mirror_order_coupon_deducted(kinds)
        # Round-16 D16-P2-1: status 3 (completed) also deducts.
        self.assertEqual(
            [o["coupon_limit_deducted"] for o in kinds["orders"]],
            [True, False, True])

    def test_round13_hysteria2_alias_and_ws_mirror(self):
        # D13-P2-1: alias keeps tls object; NBSP trims like Rust.
        out = verify._sanitize_shapes(
            {"type": " hysteria2 ",
             "protocol_settings": {"tls": {
                 "server_name": "\xa0sni.example.com\u3000",
                 "alpn": ["\xa0h3\xa0"]}}})
        self.assertEqual(out["protocol_settings"]["tls"]["server_name"],
                         "sni.example.com")
        self.assertEqual(out["protocol_settings"]["tls"]["alpn"], ["h3"])
        # D13-P2-2: Python-only \x1c is not Rust whitespace, and
        # Kelvin sign does not ascii-lower to k: both stripped.
        out = verify._sanitize_shapes(
            {"type": "vless",
             "protocol_settings": {"network": "\x1cws\x1c",
                                   "cipher": "\u212aes-128-gcm"}})
        self.assertNotIn("network", out["protocol_settings"])
        self.assertNotIn("cipher", out["protocol_settings"])

    def test_round14_network_h2_kept(self):
        # D14-P2-1: h2 is whitelisted but contains a digit; the
        # 00006 scrub regex '^[A-Za-z]+$' stripped it anyway.
        # Mirror keeps h2 (trim+lower); whitelist stays final gate.
        out = verify._sanitize_shapes(
            {"type": "vless",
             "protocol_settings": {"network": " H2 "}})
        self.assertEqual(out["protocol_settings"]["network"], "h2")
        for bad in ("h3", "ws2"):
            out = verify._sanitize_shapes(
                {"type": "vless",
                 "protocol_settings": {"network": bad}})
            self.assertNotIn("network", out["protocol_settings"])
        # Static guard: every whitelisted network in 00006 must
        # match the scrub regex in the same statement.
        import re
        sql = (Path(__file__).resolve().parents[2] / "migrations"
               / "20261229000006_round11_scrub_checks.sql").read_text()
        m = re.search(r"'network'.*? !~ '([^']+)'.*?NOT IN\s*\(([^)]+)\)",
                      sql, re.S)
        self.assertIsNotNone(m)
        for name in re.findall(r"'([a-z0-9]+)'", m.group(2)):
            self.assertRegex(name, m.group(1))

    def test_round14_verify_mirror_residue(self):
        # D14-P2-3 five shapes + D14-P2-2 alias canonicalization.
        rows = verify._normalize_v2_rows("servers", [
            {"type": " Hysteria2 ", "code": "   ",
             "protocol_settings": {}},
            {"type": "VLESS", "code": "c1", "protocol_settings": {}},
            {"type": "v2ray", "code": "c2",
             "protocol_settings": {"multiplex": {"enabled": True}}},
        ])
        self.assertEqual(rows[0]["type"], "hysteria")
        self.assertIsNone(rows[0]["code"])
        self.assertEqual(rows[1]["type"], "vless")
        self.assertEqual(rows[2]["type"], "vmess")
        self.assertTrue(
            rows[2]["protocol_settings"]["multiplex"]["enabled"])
        # \x1c-wrapped mux type: importer disables (not Rust ws).
        settings = {"multiplex": {"enabled": True}}
        verify._sanitize_mux("\x1cvmess\x1c", settings)
        self.assertFalse(settings["multiplex"]["enabled"])
        # \x1c listen_ip and IPv6 scope: stripped like importer.
        for bad in ("\x1c1.2.3.4\x1c", "fe80::1%1"):
            out = verify._sanitize_shapes(
                {"type": "vless",
                 "protocol_settings": {"listen_ip": bad}})
            self.assertNotIn("listen_ip", out["protocol_settings"], bad)
        out = verify._sanitize_shapes(
            {"type": "vless",
             "protocol_settings": {"listen_ip": " 1.2.3.4 "}})
        self.assertIn("listen_ip", out["protocol_settings"])

    def test_round15_verify_mirror_and_xhttp_trim(self):
        # D15-P2-2: whitespace xhttp + Host stripped in mirror.
        for net in (" xhttp ", "\txhttp", "\u00a0xhttp\u00a0"):
            out = verify._sanitize_shapes(
                {"type": "vless",
                 "protocol_settings": {
                     "network": net,
                     "network_settings": {"extra": {
                         "headers": {" Host ": "evil.example"}}}}})
            self.assertNotIn(
                "extra", out["protocol_settings"]["network_settings"], net)
            self.assertEqual(out["protocol_settings"]["network"], "xhttp")
        # D15-P2-3: \x1c / Kelvin forms mirror Rust, not Python.
        self.assertFalse(verify._is_protected_setting(
            "\x1cnode_auth_require_machine_token\x1c"))
        self.assertFalse(verify._is_protected_setting(
            "node_auth_require_machine_to\u212aen"))
        self.assertTrue(verify._is_protected_setting(
            " NODE_AUTH_REQUIRE_MACHINE_TOKEN "))
        rows = verify._settings_rows(
            {"settings": {"\x1cfoo\x1c": 1, " Bar ": 2}})
        names = [r["name"] for r in rows]
        self.assertIn("\x1cfoo\x1c", names)
        self.assertIn("bar", names)
        out = {"payment": "\x1cStripe\x1c", "enable": True}
        verify._mirror_payment_row(out, {})
        self.assertEqual(out["payment"], "\x1cStripe\x1c")
        self.assertFalse(out["enable"])
        self.assertFalse(verify._de_bool_mirror("\x1ctrue\x1c", True))
        self.assertTrue(verify._de_bool_mirror(" TRUE ", True))
        # rate clamp + rounding + \x1c garbage.
        self.assertEqual(verify.parse_rate_to_bps(None, -5), 0)
        self.assertEqual(verify.parse_rate_to_bps(None, 2_000_000), 1_000_000)
        self.assertEqual(verify.parse_rate_to_bps("1.23456", None), 12346)
        self.assertEqual(verify.parse_rate_to_bps("1.23454", None), 12345)
        self.assertEqual(verify.parse_rate_to_bps("\x1c1.5\x1c", None), 0)
        self.assertEqual(verify.parse_rate_to_bps(" 1.5 ", None), 15000)


    def test_round16_verify_mirrors(self):
        # D16-P2-1: coupon marker statuses 0/1/3/4 (completed +
        # discounted included), finite-limit only.
        kinds = {"coupons": [{"id": 1, "limit_use": 5},
                             {"id": 2, "limit_use": None}],
                 "orders": [{"coupon_id": 1, "status": st}
                            for st in (0, 1, 2, 3, 4, 5)]
                 + [{"coupon_id": 2, "status": 3},
                    {"coupon_id": None, "status": 3}]}
        verify._mirror_order_coupon_deducted(kinds)
        self.assertEqual(
            [o["coupon_limit_deducted"] for o in kinds["orders"]],
            [True, True, False, True, True, False, False, False])
        # D16-P2-2: \x1c is not Rust whitespace anywhere in the
        # payment/gift mirrors; webhook underscores/unicode
        # digits rejected; Stripe currency ascii-upper mirror.
        base = {"stripe_sk_live": "sk", "stripe_webhook_key": "wh"}
        # \x1c is NOT Rust whitespace: required value stays
        # non-empty after rust trim (mirror must not strip it).
        self.assertFalse(verify._payment_config_invalid(
            "Stripe", {**base, "stripe_sk_live": "\x1c"}))
        self.assertTrue(verify._payment_config_invalid(
            "Stripe", {**base, "stripe_sk_live": "   "}))
        self.assertFalse(verify._payment_config_invalid(
            "Stripe", {**base, "currency": " usd "}))
        self.assertTrue(verify._payment_config_invalid(
            "Stripe", {**base, "webhook_tolerance_secs": "1_0"}))
        self.assertTrue(verify._payment_config_invalid(
            "Stripe", {**base, "webhook_tolerance_secs": "\u0661\u0662"}))
        self.assertFalse(verify._payment_config_invalid(
            "Stripe", {**base, "webhook_tolerance_secs": " 300 "}))
        self.assertTrue(verify._payment_config_invalid(
            "EPay", {"url": "https://pay.example.com/ x",
                     "pid": 1, "key": "k"}))
        self.assertFalse(verify._payment_config_invalid(
            "EPay", {"url": "https://pay.example.com/\x1cx",
                     "pid": 1, "key": "k"}))
        with self.assertRaises(verify.BundleError):
            verify._mirror_gift_integers({"balance": "\x1c100\x1c"})
        self.assertEqual(
            verify._mirror_gift_integers({"balance": " 100 "}),
            {"balance": 100})
        # D16-P2-4: chunked servers rows get the full shared
        # mirror (type canonical, blank code, port str, defaults).
        rows = verify._normalize_v2_rows("servers", [
            {"type": " Hysteria2 ", "code": "  ", "port": 443,
             "rate": "1.5", "show": None, "enabled": None,
             "protocol_settings": {}},
            {"type": "v2ray", "code": "c1", "port": "8443",
             "rate_bps": 20000, "show": False, "enabled": True,
             "protocol_settings": {}},
        ])
        self.assertEqual(rows[0]["type"], "hysteria")
        self.assertIsNone(rows[0]["code"])
        self.assertEqual(rows[0]["port"], "443")
        self.assertEqual(rows[0]["rate_bps"], 15000)
        self.assertTrue(rows[0]["show"])
        self.assertTrue(rows[0]["enabled"])
        self.assertEqual(rows[1]["type"], "vmess")
        self.assertEqual(rows[1]["code"], "c1")
        self.assertFalse(rows[1]["show"])

    def test_round17_verify_mirrors(self):
        # D17-P2-1: gift cond_num Rust f64 grammar.
        self.assertIsNone(verify._gift_cond_num({"x": "\x1c1.5"}, "x"))
        self.assertIsNone(verify._gift_cond_num({"x": "1_0"}, "x"))
        self.assertIsNone(verify._gift_cond_num({"x": "\u0661.5"}, "x"))
        self.assertEqual(verify._gift_cond_num({"x": " 1.5 "}, "x"), 1.5)
        self.assertEqual(verify._gift_cond_num({"x": "-2e3"}, "x"), -2000.0)
        # D17-P2-2: server mirror defaults/vectors, both paths.
        row = {"type": "vless", "port": True, "group_ids": None,
               "route_ids": ["3", "x", 4, 1.5, None],
               "tags": ["a", 7, None, True],
               "protocol_settings": None, "rate_time_enable": None,
               "u": None, "d": None, "show": None, "enabled": None}
        out = verify._normalize_v2_rows("servers", [dict(row)])[0]
        self.assertEqual(out["port"], "443")
        self.assertEqual(out["group_ids"], [])
        self.assertEqual(out["route_ids"], [3, 4])
        self.assertEqual(out["tags"], ["a", "7"])
        self.assertEqual(out["protocol_settings"], {})
        self.assertFalse(out["rate_time_enable"])
        self.assertEqual((out["u"], out["d"]), (0, 0))
        out2 = verify.transform_v1_row("servers", dict(row))
        for field in ("port", "group_ids", "route_ids", "tags",
                      "protocol_settings", "rate_time_enable", "u", "d"):
            self.assertEqual(out2[field], out[field], field)
        # String-encoded vectors + numeric port.
        out3 = verify._normalize_v2_rows("servers", [
            {"type": "vless", "port": 8443, "group_ids": "[1, 2]",
             "route_ids": "[5]", "tags": '["x"]',
             "protocol_settings": {}}])[0]
        self.assertEqual(out3["port"], "8443")
        self.assertEqual(out3["group_ids"], [1, 2])
        self.assertEqual(out3["route_ids"], [5])
        self.assertEqual(out3["tags"], ["x"])
        # Idempotent double mirror.
        out4 = verify._normalize_v2_rows("servers", [dict(out)])[0]
        self.assertEqual(out4, out)
        # D17-P2-3: orders null defaults.
        orow = verify._normalize_v2_rows("orders", [
            {"status": None, "commission_status": None,
             "total_amount": None, "commission_balance": None,
             "callback_no": None}])[0]
        self.assertEqual(
            (orow["status"], orow["commission_status"],
             orow["total_amount"], orow["commission_balance"]),
            (0, 0, 0, 0))
        # D17-P2-3: target finite coupon not in bundle.
        import sqlite3, tempfile, os
        fd, db_path = tempfile.mkstemp(suffix=".db")
        os.close(fd)
        self.addCleanup(Path(db_path).unlink, missing_ok=True)
        conn = sqlite3.connect(db_path)
        self.addCleanup(conn.close)
        conn.execute(
            "CREATE TABLE v2_coupon (id INTEGER, limit_use INTEGER)")
        conn.execute("INSERT INTO v2_coupon VALUES (9, 5)")
        conn.commit()
        conn.close()
        v = verify.Verifier(target=verify.SqliteTarget(db_path))
        self.addCleanup(v.target.close)
        bundle = [{"id": 1, "coupon_id": 9, "status": 3,
                   "callback_no": None,
                   "coupon_limit_deducted": False,
                   "created_at": 1, "updated_at": 1}]
        target = [{"id": 1, "coupon_id": 9, "status": 3,
                   "callback_no": None,
                   "coupon_limit_deducted": True,
                   "created_at": 1, "updated_at": 1}]
        adjusted = v._adjust_target_rows("orders", bundle, target)
        self.assertFalse(adjusted[0]["coupon_limit_deducted"])
        # Non-qualifying status must NOT mask a real mismatch.
        bundle[0]["status"] = 2
        target[0]["status"] = 2
        adjusted = v._adjust_target_rows("orders", bundle, target)
        self.assertTrue(adjusted[0]["coupon_limit_deducted"])


    def test_round18_verify_numeric_width(self):
        # D18-P2-1: NaN/Infinity constants and 1e999 in
        # string-encoded vectors mirror serde rejection ([]),
        # never crash; out-of-i64 values drop like as_i64.
        self.assertEqual(verify._normalize_json_i64_vec("[NaN]"), [])
        self.assertEqual(verify._normalize_json_i64_vec("[1e999]"), [])
        self.assertEqual(verify._normalize_json_i64_vec("[Infinity]"), [])
        self.assertEqual(verify._normalize_json_array_values("[NaN]"), [])
        self.assertEqual(verify._normalize_json_string_vec("[NaN]"), [])
        big = 99999999999999999999
        self.assertEqual(
            verify._normalize_json_i64_vec([str(big), big, 7, -big]),
            [7])
        self.assertEqual(
            verify._normalize_json_i64_vec(
                [2 ** 63 - 1, -(2 ** 63), 2 ** 63]),
            [2 ** 63 - 1, -(2 ** 63)])
        # Non-finite list elements / port do not crash.
        self.assertEqual(
            verify._normalize_json_i64_vec([float("nan"), float("inf"), 3]),
            [3])
        row = verify._normalize_v2_rows("servers", [
            {"type": "vless", "port": float("inf"),
             "group_ids": "[NaN]", "route_ids": "[1e999]",
             "tags": [float("inf")], "protocol_settings": {}}])[0]
        self.assertEqual(row["group_ids"], [])
        self.assertEqual(row["route_ids"], [])
        self.assertEqual(row["tags"], ["inf"])
        self.assertEqual(row["port"], "inf")

    def test_round19_verify_numeric_width_residual(self):
        # D19-P2-1: top-level/JSONL/manifest bare loads,
        # int/ts OverflowError, group_ids/JSON-column width,
        # tags/port exponent form.
        import math
        import tempfile
        from pathlib import Path as _P
        # 1. Top-level bundle with Infinity in an int field:
        # clean BundleError, not a crash / nan hash.
        with tempfile.TemporaryDirectory() as td:
            bundle = _P(td) / "bundle.json"
            bundle.write_text(
                '{"users": [{"id": Infinity}]}', encoding="utf-8")
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(bundle)
            bundle.write_text(
                '{"users": [{"id": 1e999}]}', encoding="utf-8")
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(bundle)
        # int/ts conversions never crash on non-finite.
        self.assertIsNone(verify._int_or_none(float("inf")))
        self.assertIsNone(verify._int_or_none(float("nan")))
        self.assertIsNone(verify.ts_or_none(float("inf")))
        self.assertIsNone(verify.plan_transfer_to_bytes(float("inf")))
        self.assertIsNone(verify.ip_int_to_dotted(float("nan")))
        row = verify.transform_v1_row("users", {"id": float("inf")})
        self.assertIsNone(row["id"])
        # 2. group_ids over-u64 normalizes to the serde f64
        # integer, list and string forms alike; nan -> [].
        big = 99999999999999999999
        self.assertEqual(
            verify._normalize_json_array_values([big]),
            [100000000000000000000])
        self.assertEqual(
            verify._normalize_json_array_values(f"[{big}]"),
            [100000000000000000000])
        self.assertEqual(
            verify._normalize_json_array_values([float("nan")]), [])
        # 3. JSON column string forms: serde failure keeps
        # the verbatim string like the importer.
        self.assertEqual(verify._json_or_none("[NaN]"), "[NaN]")
        self.assertEqual(verify._json_or_none("1e999"), "1e999")
        self.assertEqual(
            verify._json_or_none(f"[{big}]"), [100000000000000000000])
        # 4. tags/port exponent forms match serde/ryu.
        self.assertEqual(verify._rust_number_str(1e16), "1e16")
        self.assertEqual(verify._rust_number_str(1e-7), "1e-7")
        self.assertEqual(verify._rust_number_str(1e-5), "0.00001")
        self.assertEqual(
            verify._normalize_json_string_vec([1e16]), ["1e16"])
        self.assertTrue(math.isfinite(1e16))

    def test_round20_verify_numeric_width_second_layer(self):
        # D20-P2-1 four forms: parse_int crash, integer
        # over-range false-red, chunked JSON/tags not
        # normalized, transform dirty types uncaught.
        import tempfile
        from pathlib import Path as _P
        big = 99999999999999999999  # > u64::MAX, f64 in serde
        huge = "1" + "0" * 400  # beyond f64: serde rejects
        # Form 1: parse_int mirrors serde width one place.
        self.assertEqual(verify._loads_serde_round18(f"[{big}]"), [1e20])
        self.assertEqual(
            verify._loads_serde_round18(f"[{-big}]"), [-1e20])
        with self.assertRaises(ValueError):
            verify._loads_serde_round18(f"[{huge}]")
        with tempfile.TemporaryDirectory() as td:
            bundle = _P(td) / "bundle.json"
            bundle.write_text(
                '{"users": [{"id": ' + huge + "}]}", encoding="utf-8")
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(bundle)
        # Deep nesting: serde 128 limit, clean ValueError at
        # both auditor depths, never RecursionError.
        for depth in (200, 2000, 20000):
            with self.assertRaises(ValueError):
                verify._loads_serde_round18("[" * depth + "]" * depth)
        # Normalizer overflow is ValueError, callers cope.
        self.assertEqual(verify._normalize_json_array_values([10 ** 400]), [])
        self.assertEqual(
            verify._json_or_none(f"[{huge}]"), f"[{huge}]")
        self.assertIsNone(verify._gift_cond_num({"x": 10 ** 400}, "x"))
        # Form 2: integer over-range ryu form.
        self.assertEqual(verify._rust_number_str(big), "1e20")
        self.assertEqual(verify._rust_number_str(-big), "-1e20")
        self.assertEqual(
            verify._normalize_json_string_vec([big]), ["1e20"])
        self.assertEqual(verify.encode_setting_value(big), "1e20")
        self.assertEqual(
            verify.encode_setting_value([1e16, big, 1.0]),
            "[1e16,1e20,1.0]")
        self.assertEqual(
            verify.encode_setting_value({"a": 1e16}), '{"a":1e16}')
        # Form 3: chunked JSON fields + plans/notices tags.
        rows = verify._normalize_v2_rows(
            "orders", [{"surplus_order_ids": [big, 1e16]}])
        self.assertEqual(
            rows[0]["surplus_order_ids"],
            [100000000000000000000, 10000000000000000])
        rows = verify._normalize_v2_rows(
            "coupons", [{"limit_plan_ids": [big]}])
        # Round-21 correction: limit_plan_ids is i64-vec
        # mirrored, so an over-i64 element drops (the round-20
        # generic normalization kept it and false-redded).
        self.assertEqual(rows[0]["limit_plan_ids"], [])
        rows = verify._normalize_v2_rows(
            "access_tokens", [{"abilities": [big]}])
        self.assertEqual(
            rows[0]["abilities"], [100000000000000000000])
        self.assertEqual(
            verify.transform_v1_row("plans", {"tags": [1e16, big]})["tags"],
            ["1e16", "1e20"])
        self.assertEqual(
            verify.transform_v1_row("notices", {"tags": [1, "a"]})["tags"],
            ["1", "a"])
        # Form 4: dirty types never crash transform/normalize.
        pay = verify.transform_v1_row("payments", {
            "handling_fee_percent": 1e308,
            "handling_fee_fixed": "x"})
        self.assertEqual(pay["handling_fee_percent_bps"], 10000)
        self.assertEqual(pay["handling_fee_fixed"], "x")
        pay = verify.transform_v1_row(
            "payments", {"handling_fee_fixed": [1]})
        self.assertEqual(pay["handling_fee_fixed"], [1])
        self.assertEqual(
            verify.transform_v1_row(
                "servers", {"rate_bps": "x"})["rate_bps"], "x")
        user = verify.transform_v1_row(
            "users", {"telegram_id": "x", "discount": "x"})
        self.assertEqual(user["telegram_id"], "x")
        self.assertEqual(user["discount"], "x")
        # Normal forms unchanged (no false red introduced).
        self.assertEqual(verify._loads_serde_round18("[1, 1.5]"), [1, 1.5])
        self.assertEqual(verify.encode_setting_value([1, "a"]), '[1,"a"]')
        self.assertEqual(
            verify.transform_v1_row("plans", {"tags": ["a"]})["tags"], ["a"])

    def test_round21_verify_dirty_shapes_third_layer(self):
        # D21-P2-1 three forms: row shape / mixed-id crash,
        # over-long digit string int() crash, special-semantics
        # JSON fields false-red. Plus multi-row / cross-kind
        # fuzz extension (single-field matrix cannot see these).
        import itertools
        import tempfile
        from pathlib import Path as _P
        big = "1" * 5000
        # Form 1a: non-dict rows, v1 + chunked, clean BundleError.
        for bad in (1, [], "x", None, True, 1.5):
            with self.assertRaises(verify.BundleError):
                verify.transform_v1_row("users", bad)
            with self.assertRaises(verify.BundleError):
                verify._normalize_v2_rows("users", [bad])
            with self.assertRaises(verify.BundleError):
                verify._normalize_v2_rows("orders", [{"id": 1}, bad])
        with tempfile.TemporaryDirectory() as td:
            bundle = _P(td) / "bundle.json"
            bundle.write_text('{"users": [1]}', encoding="utf-8")
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(bundle)
        # Form 1b: mixed-type ids across rows / kinds, no crash.
        rows = [{"id": [1]}, {"id": 2}, {"id": "x"}, {"id": 1.5},
                {"id": 1}, {"id": None}, {"id": {"a": 1}}]
        ordered = verify.bundle_rows_sorted("users", list(rows))
        self.assertEqual([r["id"] for r in ordered[:2]], [1, 2])
        kinds = {"coupons": [{"id": [1], "limit_use": 3},
                             {"id": 2, "limit_use": None}],
                 "orders": [{"coupon_id": [1], "status": 3},
                            {"coupon_id": {"a": 1}, "status": 3},
                            {"coupon_id": 2, "status": 3}]}
        verify._mirror_order_coupon_deducted(kinds)
        self.assertEqual(
            [r["coupon_limit_deducted"] for r in kinds["orders"]],
            [True, False, False])
        comm = verify._normalize_v2_rows("commission_logs", [
            {"id": [1], "trade_no": "a", "invite_user_id": 1},
            {"id": 2, "trade_no": "a", "invite_user_id": 1}])
        self.assertEqual(
            [r["is_legacy_duplicate"] for r in comm], [True, False])
        # Form 2: 5000-digit strings at the four entries.
        self.assertEqual(
            verify._normalize_json_i64_vec([big, "3"]), [3])
        self.assertEqual(
            verify._normalize_v2_rows(
                "servers", [{"route_ids": [big]}])[0]["route_ids"], [])
        with self.assertRaises(verify.BundleError):
            verify._mirror_gift_integer(big, "balance")
        self.assertTrue(verify._payment_config_invalid(
            "Stripe", {"webhook_tolerance_secs": big}))
        self.assertEqual(verify.parse_rate_to_bps(big, None), 1000000)
        self.assertEqual(verify.parse_rate_to_bps("-" + big, None), 0)
        self.assertEqual(
            verify.parse_rate_to_bps("0" * 5000 + "1.5", None), 15000)
        # Leading zeros do not make a small value unparseable.
        self.assertEqual(verify._parse_i64_str_round21("0" * 5000 + "7"), 7)
        self.assertIsNone(verify._parse_i64_str_round21(big))
        # Form 3: four special-semantics fields vs importer.
        coupon = verify.transform_v1_row("coupons", {
            "limit_plan_ids": [99999999999999999999, "3", 1.0, 2],
            "limit_period": ["month_price", 1, "monthly", "weird"]})
        self.assertEqual(coupon["limit_plan_ids"], [3, 2])
        self.assertEqual(
            coupon["limit_period"], ["monthly", "monthly", "weird"])
        self.assertIsNone(verify.transform_v1_row(
            "coupons", {"limit_plan_ids": None})["limit_plan_ids"])
        self.assertIsNone(verify.transform_v1_row(
            "coupons", {"limit_period": None})["limit_period"])
        chunked = verify._normalize_v2_rows("coupons", [{
            "limit_plan_ids": "[3, \"4\"]",
            "limit_period": '["month_price", "monthly"]'}])
        self.assertEqual(chunked[0]["limit_plan_ids"], [3, 4])
        self.assertEqual(
            chunked[0]["limit_period"], ["monthly", "monthly"])
        tokens = verify._normalize_v2_rows("access_tokens", [
            {"abilities": None}, {"abilities": {"a": 1}}, {},
            {"abilities": '["read"]'}, {"abilities": "junk"}])
        self.assertEqual(
            [r["abilities"] for r in tokens],
            [["*"], [], ["*"], ["read"], []])
        self.assertEqual(verify.transform_v1_row(
            "access_tokens", {"abilities": None})["abilities"], ["*"])
        self.assertEqual(verify.transform_v1_row(
            "server_routes", {"match": None})["match"], [])
        self.assertEqual(
            verify._normalize_v2_rows(
                "server_routes", [{}])[0]["match"], [])
        # Fuzz extension: multi-row + cross-kind dirty combos
        # through transform/normalize/sort/mirror never crash
        # (BundleError is a clean rejection).
        dirty = [None, True, 0, 1.5, "x", big, [], [1], {}, {"a": [1]}]
        crashes = 0
        for kind in ("users", "orders", "coupons", "servers",
                     "access_tokens", "server_routes",
                     "commission_logs", "payments"):
            for a, b in itertools.product(dirty, repeat=2):
                try:
                    out = [verify.transform_v1_row(
                        kind, {"id": a, "coupon_id": b,
                               "limit_plan_ids": [a, b],
                               "limit_period": [a, b],
                               "abilities": a, "match": b,
                               "route_ids": [a], "rate": b}),
                        verify.transform_v1_row(kind, {"id": b})]
                    verify._normalize_v2_rows(kind, [dict(r) for r in out])
                    verify.bundle_rows_sorted(kind, out)
                    verify._mirror_order_coupon_deducted(
                        {"coupons": out, "orders": out})
                except verify.BundleError:
                    pass
                except Exception:
                    crashes += 1
        self.assertEqual(crashes, 0)

    def test_round22_verify_manifest_shapes_fourth_layer(self):
        # D22-P2-1: manifest container/field shapes, check-stage
        # row shapes, negative tally false-green, limit_period
        # trim false-red. Fuzz: every field path of a legal
        # manifest x 13 dirty values through load_bundle + the
        # bundle-only check sequence; crashes must be 0
        # (BundleError / recorded fail are conclusions).
        import copy
        import hashlib
        import tempfile
        from pathlib import Path as _P

        # Form 4: \x1c period mirror keeps verbatim (Rust trim).
        self.assertEqual(
            verify._mirror_limit_period_round21(["\x1cmonthly\x1c"]),
            ["\x1cmonthly\x1c"])
        self.assertEqual(
            verify._mirror_limit_period_round21([" monthly "]),
            ["monthly"])
        # Form 2: negative tally must record fail, not reconcile.
        tally = {f: 0 for f in verify.TALLY_FIELDS}
        tally.update(source=0, exported=5, quarantined=-5)
        v = verify.Verifier(target=None)
        v.check_tallies({"kinds": {"users": {"tallies": tally}}})
        self.assertEqual(
            [(c["name"], c["status"]) for c in v.checks],
            [("users.tallies", "fail")])
        # Negative quarantine count: recorded fail, not skipped.
        with tempfile.TemporaryDirectory() as td:
            v = verify.Verifier(target=None)
            v.check_manifest_integrity(
                _P(td),
                {"shape": "step4-schema", "kinds": {},
                 "quarantine": {"count": -3, "files": []}},
                {})
            self.assertIn(
                ("manifest.quarantine.count", "fail"),
                [(c["name"], c["status"]) for c in v.checks])
        # Form 3: mixed-type ids in check_kind conclude.
        v = verify.Verifier(target=None)
        v.check_kind("users", [{"id": 1}, {"id": "x"}, {"id": [1]}],
                     {"count": 3})
        self.assertIn(
            ("users.ids", "fail"),
            [(c["name"], c["status"]) for c in v.checks])
        # Aggregation / admin-override dirty rows conclude.
        v = verify.Verifier(target=None)
        v.check_stat_users_aggregation(
            {"kinds": {"stat_users": {"aggregation": {
                "output_rows": 1, "input_u": 0, "output_u": 0,
                "input_d": 0, "output_d": 0}}}},
            {"stat_users": [{"u": "5", "user_id": [1]}]})
        self.assertEqual(v.checks[-1]["status"], "fail")
        v = verify.Verifier(target=None)
        v.check_admin_override(
            {"admin_override": {"user_id": 1, "new_email": 5}},
            {"users": [{"id": 1, "email": [1], "is_admin": True}]})
        self.assertEqual(v.checks[-1]["status"], "fail")
        # Target-face dirty shapes with a fake target.
        class _FakeTarget:
            kind = "sqlite"
            def plan_row(self, pid): return None
            def order_plan(self, oid): return None
            def row_exists(self, t, i): return False
            def orders_with_plan(self, sid): return 0
            def plugin_codes(self): return []
            def count(self, t): return 0
            def min_ts(self, t, c): return None
            def count_before(self, t, c, cut): return 0
        for manifest in (
                {"sentinel_plan": "x", "orphans": {"orders_missing_plan": 5}},
                {"sentinel_plan": {"id": 0}, "orphans": {"orders_missing_plan": [{"order_id": [1]}]}},
                {"hidden_plans": [1, {"id": [1]}, {"id": "x"}]},
                {"hidden_plans": 5},
                {"dropped": "x"},
                {"dropped": [1, {"kind": 5}]},
                {"skipped_tables": [1], "dropped_tables": "x"},
                {"retention_cutoffs": [1]},
                {"retention_cutoffs": "x", "exported_at": 10 ** 30},
                {"exported_at": 1e308}):
            v = verify.Verifier(target=_FakeTarget())
            v.check_sentinel(manifest)
            v.check_hidden_plans(manifest, {"plans": [{"id": [1], "show": False}]})
            v.check_dropped(manifest)
            v.check_retention(manifest)
            self.assertTrue(v.checks, manifest)

        def base_manifest(bundle_dir):
            users = '{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 100, "is_admin": true}' + chr(10)
            (bundle_dir / "users.jsonl").write_text(users)
            (bundle_dir / "bundle.json").write_text("{}")
            usha = hashlib.sha256(users.encode()).hexdigest()
            bsha = hashlib.sha256(b"{}").hexdigest()
            tally = {f: 0 for f in verify.TALLY_FIELDS}
            tally.update(source=1, exported=1)
            return {
                "bundle_format_version": 2, "exported_at": 1799000000,
                "bundle_json_sha256": bsha, "resumed_from": None,
                "files": [{"kind": "users", "path": "users.jsonl",
                           "sha256": usha, "min_id": 1, "max_id": 1,
                           "rows": 1}],
                "kinds": {
                    "users": {"exported": 1, "files": ["users.jsonl"],
                              "sha256": usha, "min_id": 1, "max_id": 1,
                              "hash_fields": [["id", "int"]],
                              "money_columns": [], "chunk_size": 5000,
                              "chunk_hashes": [{"first_id": 1,
                                                "last_id": 1, "rows": 1,
                                                "sha256": "x" * 64}],
                              "rows_in_bundle_json": None,
                              "source_money": {},
                              "source_money_unparseable": 0,
                              "aggregation": None, **tally,
                              "latest_run": dict(tally)},
                    "stat_users": {"exported": 0, "files": [],
                                   "aggregation": {
                                       "output_rows": 0, "input_u": 0,
                                       "output_u": 0, "input_d": 0,
                                       "output_d": 0}}},
                "quarantine": {"count": 0, "files": [], "file": None,
                               "sha256": None, "reasons": {}},
                "orphans": {"orders_missing_plan": [],
                            "orders_missing_user_quarantined": []},
                "sentinel_plan": {"id": 0, "name": "x"},
                "hidden_plans": [], "dropped": [],
                "skipped_tables": {}, "dropped_tables": {},
                "retention_cutoffs": {},
                "admin_override": {"user_id": 1,
                                   "new_email": "a@example.com",
                                   "password_changed": False},
            }

        def field_paths(obj, prefix=()):
            out = []
            if isinstance(obj, dict):
                for k, val in obj.items():
                    out.append(prefix + (k,))
                    out += field_paths(val, prefix + (k,))
            elif isinstance(obj, list):
                for i, val in enumerate(obj):
                    out.append(prefix + (i,))
                    out += field_paths(val, prefix + (i,))
            return out

        dirty = [None, True, 5, 1.5, "x", "1" * 5000, [], [1], {},
                 {"a": 1}, -5, [[]], [[1]]]
        crashes = []
        combos = 0
        with tempfile.TemporaryDirectory() as td:
            bundle_dir = _P(td)
            base = base_manifest(bundle_dir)
            for path in field_paths(base):
                for dv in dirty:
                    combos += 1
                    manifest = copy.deepcopy(base)
                    cur = manifest
                    for key in path[:-1]:
                        cur = cur[key]
                    cur[path[-1]] = copy.deepcopy(dv)
                    (bundle_dir / "manifest.json").write_text(
                        json.dumps(manifest))
                    try:
                        _ver, loaded, kinds, _info = verify.load_bundle(
                            bundle_dir)
                        v = verify.Verifier(target=None)
                        v.check_manifest_integrity(bundle_dir, loaded, kinds)
                        v.check_tallies(loaded)
                        v.check_stat_users_aggregation(loaded, kinds)
                        manifest_files = loaded.get("files") or []
                        for kind in sorted(kinds):
                            v.check_kind(
                                kind, kinds[kind],
                                (loaded.get("kinds") or {}).get(kind),
                                manifest_files)
                        v.check_sentinel(loaded)
                        v.check_admin_override(loaded, kinds)
                    except verify.BundleError:
                        pass
                    except Exception as exc:  # noqa: BLE001
                        crashes.append((path, type(exc).__name__, str(exc)))
        self.assertGreaterEqual(combos, 663)
        self.assertEqual(crashes, [])

    def test_round23_verify_coverage_fifth_layer(self):
        # D23-P2-1 (`round23_verify_coverage`): coverage
        # false-greens, lone surrogate / bad UTF-8, exported_at
        # string extremes, SqliteTarget wrapping. Fuzz:
        # manifest field paths x 32 dirty values >= 1604
        # combos, crashes must be 0.
        import copy
        import hashlib
        import tempfile
        from pathlib import Path as _P
        # Lone surrogates rejected; valid pair accepted.
        for bad in ('"\\ud800"', '"\\udc00"', '"\\ud800x"',
                    '{"a":"\\udfff"}'):
            with self.assertRaises(ValueError):
                verify._loads_serde_round18(bad)
        self.assertEqual(
            verify._loads_serde_round18('"\\ud83d\\ude00"'),
            "\U0001F600")
        # Round-28 D28-P2-7: chrono-range extremes derive
        # epochs (same parser as load); only out-of-grammar
        # forms are None.
        for val, epoch in (
                ("9999-12-31T23:59:59Z", 253402300799),
                ("0000-01-01T00:00:00Z", -62167219200),
                ("2100-01-02T00:00:00Z", 4102531200)):
            self.assertEqual(
                verify.Verifier._exported_at_epoch(
                    {"exported_at": val}), epoch, val)
        self.assertIsNotNone(verify.Verifier._exported_at_epoch(
            {"exported_at": "2026-01-01T00:00:00Z"}))
        # Resumed without latest_run -> fail.
        tally = {f: 0 for f in verify.TALLY_FIELDS}
        v = verify.Verifier(target=None)
        v.check_tallies({"resumed_from": "x", "kinds": {
            "users": {"tallies": tally, "latest_run": None}}})
        self.assertEqual(v.checks[-1]["status"], "fail")
        # Chunk coverage: narrowed range + wrong rows -> fail.
        v = verify.Verifier(target=None)
        v.check_kind("users", [{"id": 1}, {"id": 2}, {"id": 3}],
                     {"count": 3, "chunk_hashes": [
                         {"first_id": 1, "last_id": 2, "rows": 99,
                          "sha256": None}]})
        self.assertIn(
            ("users.hash.chunk_coverage", "fail"),
            [(c["name"], c["status"]) for c in v.checks])
        # SqliteTarget wrapping + i64 bind guard.
        with tempfile.TemporaryDirectory() as td:
            tgt = verify.SqliteTarget(str(_P(td) / "t.db"))
            with self.assertRaises(verify.TargetError):
                tgt.fk_violations("nope", "x", "alsono")
            with self.assertRaises(verify.TargetError):
                tgt.row_exists("v2_user", 2 ** 70)
            with self.assertRaises(verify.TargetError):
                tgt.count_before("v2_user", "created_at", 2 ** 70)
        # files[] undeclared kind + rows mismatch -> fail;
        # bundle.json undeclared small kind -> BundleError;
        # invalid UTF-8 JSONL -> BundleError.
        with tempfile.TemporaryDirectory() as td:
            d = _P(td)
            users = '{"id": 1}\n'
            (d / "users.jsonl").write_text(users)
            (d / "orders.jsonl").write_text(users)
            (d / "bundle.json").write_text('{"plans": [{"id": 1}]}')
            usha = hashlib.sha256(users.encode()).hexdigest()
            manifest = {
                "bundle_format_version": 2,
                "bundle_json_sha256": hashlib.sha256(
                    b'{"plans": [{"id": 1}]}').hexdigest(),
                "files": [{"kind": "users", "path": "users.jsonl",
                           "sha256": usha, "min_id": 1, "max_id": 1,
                           "rows": 5},
                          {"kind": "orders", "path": "orders.jsonl",
                           "sha256": usha, "rows": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": []}}
            (d / "manifest.json").write_text(json.dumps(manifest))
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(d)
            (d / "bundle.json").write_text("{}")
            manifest["bundle_json_sha256"] = hashlib.sha256(
                b"{}").hexdigest()
            (d / "manifest.json").write_text(json.dumps(manifest))
            # Round-24: files[] kind absent from kinds now
            # rejects at load (cross-file set equality), still
            # a hard fail, never a PASS.
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(d)
            (d / "users.jsonl").write_bytes(b'{"id": 1}\n\xff\xfe\n')
            with self.assertRaises(verify.BundleError):
                verify.load_bundle(d)

        def base_manifest(bundle_dir):
            users = '{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 100, "is_admin": true}' + chr(10)
            (bundle_dir / "users.jsonl").write_text(users)
            (bundle_dir / "bundle.json").write_text("{}")
            usha = hashlib.sha256(users.encode()).hexdigest()
            bsha = hashlib.sha256(b"{}").hexdigest()
            tally = {f: 0 for f in verify.TALLY_FIELDS}
            tally.update(source=1, exported=1)
            return {
                "bundle_format_version": 2, "exported_at": 1799000000,
                "bundle_json_sha256": bsha, "resumed_from": None,
                "files": [{"kind": "users", "path": "users.jsonl",
                           "sha256": usha, "min_id": 1, "max_id": 1,
                           "rows": 1}],
                "kinds": {
                    "users": {"exported": 1, "files": ["users.jsonl"],
                              "sha256": usha, "min_id": 1, "max_id": 1,
                              "hash_fields": [["id", "int"]],
                              "money_columns": [], "chunk_size": 5000,
                              "chunk_hashes": [{"first_id": 1,
                                                "last_id": 1, "rows": 1,
                                                "sha256": "x" * 64}],
                              "rows_in_bundle_json": None,
                              "source_money": {},
                              "source_money_unparseable": 0,
                              "aggregation": None, **tally,
                              "latest_run": dict(tally)},
                    "stat_users": {"exported": 0, "files": [],
                                   "aggregation": {
                                       "output_rows": 0, "input_u": 0,
                                       "output_u": 0, "input_d": 0,
                                       "output_d": 0}}},
                "quarantine": {"count": 0, "files": [], "file": None,
                               "sha256": None, "reasons": {}},
                "orphans": {"orders_missing_plan": [],
                            "orders_missing_user_quarantined": []},
                "sentinel_plan": {"id": 0, "name": "x"},
                "hidden_plans": [], "dropped": [],
                "skipped_tables": {}, "dropped_tables": {},
                "retention_cutoffs": {},
                "admin_override": {"user_id": 1,
                                   "new_email": "a@example.com",
                                   "password_changed": False},
            }

        def field_paths(obj, prefix=()):
            out = []
            if isinstance(obj, dict):
                for k, val in obj.items():
                    out.append(prefix + (k,))
                    out += field_paths(val, prefix + (k,))
            elif isinstance(obj, list):
                for i, val in enumerate(obj):
                    out.append(prefix + (i,))
                    out += field_paths(val, prefix + (i,))
            return out

        dirty = [None, True, False, 0, 5, -5, 1.5, "x", "", "1" * 5000,
                 [], [1], [[]], {}, {"a": 1}, [[1]], 2 ** 70, -(2 ** 70),
                 1e308, "9999-12-31T23:59:59Z", "0001-01-01T00:00:00Z",
                 "\\ud800", {"kind": "orders"}, ["users.jsonl"],
                 "users.jsonl", 4102444801, -1, [None], {"rows": 99},
                 "bundle.json", [["id", "int"]], [1, 2, 3]]
        crashes = []
        combos = 0
        with tempfile.TemporaryDirectory() as td:
            bundle_dir = _P(td)
            base = base_manifest(bundle_dir)
            paths = field_paths(base)
            for path in paths:
                for dv in dirty:
                    combos += 1
                    manifest = copy.deepcopy(base)
                    cur = manifest
                    for key in path[:-1]:
                        cur = cur[key]
                    cur[path[-1]] = copy.deepcopy(dv)
                    (bundle_dir / "manifest.json").write_text(
                        json.dumps(manifest))
                    try:
                        _ver, loaded, kinds, _info = verify.load_bundle(
                            bundle_dir)
                        v = verify.Verifier(target=None)
                        v.check_manifest_integrity(bundle_dir, loaded, kinds)
                        v.check_tallies(loaded)
                        v.check_stat_users_aggregation(loaded, kinds)
                        manifest_files = loaded.get("files") or []
                        for kind in sorted(kinds):
                            v.check_kind(
                                kind, kinds[kind],
                                (loaded.get("kinds") or {}).get(kind),
                                manifest_files)
                        v.check_sentinel(loaded)
                        v.check_admin_override(loaded, kinds)
                        v.check_retention(loaded)
                        v.check_dropped(loaded)
                        v.check_hidden_plans(loaded, kinds)
                    except verify.BundleError:
                        pass
                    except Exception as exc:  # noqa: BLE001
                        crashes.append((path, repr(dv)[:40],
                                        type(exc).__name__, str(exc)))
            # Omission combos: delete each field path.
            for path in paths:
                combos += 1
                manifest = copy.deepcopy(base)
                cur = manifest
                for key in path[:-1]:
                    cur = cur[key]
                try:
                    del cur[path[-1]]
                except (KeyError, IndexError, TypeError):
                    continue
                (bundle_dir / "manifest.json").write_text(
                    json.dumps(manifest))
                try:
                    _ver, loaded, kinds, _info = verify.load_bundle(
                        bundle_dir)
                    v = verify.Verifier(target=None)
                    v.check_manifest_integrity(bundle_dir, loaded, kinds)
                    v.check_tallies(loaded)
                    for kind in sorted(kinds):
                        v.check_kind(kind, kinds[kind],
                                     (loaded.get("kinds") or {}).get(kind),
                                     loaded.get("files") or [])
                except verify.BundleError:
                    pass
                except Exception as exc:  # noqa: BLE001
                    crashes.append((path, "DELETE",
                                    type(exc).__name__, str(exc)))
        self.assertGreaterEqual(combos, 1604)
        self.maxDiff = None
        self.assertEqual(crashes, [])

    def test_round24_verify_cross_file_sixth_layer(self):
        # D24-P2-1 (`round24_verify_cross_file`): cross-file
        # list divergence false-green, dirty declarations,
        # kind-set alignment, duplicate ids, target crashes.
        # Extended fuzz at the end: cross-file/dirty/target
        # combos, crashes=0 and every false-green shape fails.
        import copy
        import hashlib
        import tempfile
        from pathlib import Path as _P

        def bundle(d, manifest, files):
            for name, content in files.items():
                if isinstance(content, bytes):
                    (d / name).write_bytes(content)
                else:
                    (d / name).write_text(content)
            (d / "manifest.json").write_text(json.dumps(manifest))

        def sha(text):
            return hashlib.sha256(text.encode()).hexdigest()

        def base(users_text='{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 100}' + chr(10)):
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users", "path": "users.jsonl",
                           "sha256": sha(users_text), "rows": 1,
                           "min_id": 1, "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": []},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        crashes = []
        combos = 0

        def expect_reject(label, manifest, files):
            nonlocal combos
            combos += 1
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                bundle(d, manifest, files)
                try:
                    _v, loaded, kinds, _i = verify.load_bundle(d)
                    v = verify.Verifier(target=None)
                    v.check_manifest_integrity(d, loaded, kinds)
                    for kind in sorted(kinds):
                        v.check_kind(kind, kinds[kind],
                                     (loaded.get("kinds") or {})
                                     .get(kind),
                                     loaded.get("files") or [])
                    if not any(c["status"] == "fail"
                               for c in v.checks):
                        crashes.append((label, "FALSE-GREEN"))
                except verify.BundleError:
                    pass
                except Exception as exc:  # noqa: BLE001
                    crashes.append((label, type(exc).__name__,
                                    str(exc)))

        # 1. Path substitution: kinds reads a, files[]/importer b.
        m, f = base()
        f["a.jsonl"] = '{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 100}' + chr(10)
        f["b.jsonl"] = '{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 999999}' + chr(10)
        del f["users.jsonl"]
        m["kinds"]["users"]["files"] = ["a.jsonl"]
        m["files"] = [{"kind": "users", "path": "b.jsonl",
                       "sha256": sha(f["b.jsonl"]), "rows": 1,
                       "min_id": 1, "max_id": 1}]
        expect_reject("path-substitution", m, f)
        # 2. Same file claimed by two kinds.
        m, f = base()
        m["kinds"]["orders"] = {"exported": 1,
                                "files": ["users.jsonl"]}
        expect_reject("dual-claim", m, f)
        # 3. Extra chunk, declarations omitted.
        m, f = base()
        f["extra.jsonl"] = '{"id": 2}\n{"id": 3}\n'
        m["files"].append({"kind": "users", "path": "extra.jsonl",
                            "sha256": sha(f["extra.jsonl"])})
        expect_reject("extra-chunk-omitted-decl", m, f)
        # 4. Small kind mixing bundle.json + jsonl.
        m, f = base()
        f["plans.jsonl"] = '{"id": 1}\n'
        m["kinds"]["plans"] = {"exported": 1,
                               "files": ["bundle.json",
                                         "plans.jsonl"]}
        m["files"].append({"kind": "plans", "path": "plans.jsonl",
                            "sha256": sha(f["plans.jsonl"]),
                            "rows": 0})
        expect_reject("small-kind-mixed", m, f)
        # 5. Quarantine only in files[], garbage content.
        m, f = base()
        f["q.jsonl"] = b"\xff\xfe not json\n"
        m["files"].append({"kind": "quarantine", "path": "q.jsonl",
                            "sha256": hashlib.sha256(
                                f["q.jsonl"]).hexdigest(),
                            "rows": 1})
        expect_reject("quarantine-files-only-garbage", m, f)
        # 5b. Quarantine declared both sides, garbage content.
        m, f = base()
        f["q.jsonl"] = "not json\n"
        m["quarantine"] = {"count": 1, "files": ["q.jsonl"]}
        m["files"].append({"kind": "quarantine", "path": "q.jsonl",
                            "sha256": sha(f["q.jsonl"]), "rows": 1})
        expect_reject("quarantine-garbage-content", m, f)
        # 6. Dirty rows/min/max types.
        for field, val in (("rows", "99"), ("rows", -5),
                           ("rows", 99.0), ("rows", True),
                           ("min_id", "99"), ("min_id", 99.0),
                           ("max_id", "1"), ("kind", 5),
                           ("path", 5)):
            m, f = base()
            m["files"][0][field] = val
            expect_reject(f"dirty-{field}={val!r}", m, f)
        # 7. bundle.json alien shapes.
        for label, bj in (
                ("plans-dict", '{"plans": {"id": 1}}'),
                ("plans-str", '{"plans": "x"}'),
                ("users-dict", '{"users": {"id": 1}}'),
                ("settings-list", '{"settings": []}'),
                ("settings-str", '{"settings": "x"}'),
                ("plugins-dict", '{"plugins": {"id": 1}}')):
            m, f = base()
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            expect_reject(label, m, f)
        # 8. Kind-set alignment: subscribe chunk rejects,
        # plugins declaration accepts (importer drops).
        m, f = base()
        f["sub.jsonl"] = '{"id": 1}\n'
        m["kinds"]["subscribe_logs"] = {"exported": 1,
                                        "files": ["sub.jsonl"]}
        m["files"].append({"kind": "subscribe_logs",
                            "path": "sub.jsonl",
                            "sha256": sha(f["sub.jsonl"]),
                            "rows": 1})
        expect_reject("subscribe-chunk", m, f)
        m, f = base()
        m["kinds"]["plugins"] = {"exported": 0, "files": []}
        m["kinds"]["subscribe_logs"] = {"exported": 0, "files": []}
        with tempfile.TemporaryDirectory() as td:
            d = _P(td)
            bundle(d, m, f)
            _v, _l, kinds, _i = verify.load_bundle(d)
            self.assertEqual(kinds["subscribe_logs"], [])
        # 9. retention_cutoffs dirty values.
        # Round-26: float retention is importer-truncated
        # (accepted), no longer a reject shape.
        for val in ("x", True, [], {}):
            m, f = base()
            m["retention_cutoffs"] = {"stat_users": val}
            expect_reject(f"retention-{val!r}", m, f)
        # 10. Duplicate int id rows.
        m, f = base('{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 100}' + chr(10)
                    + '{"id": 1, "email": "a@example.com", "password": "x", "password_algo": null, "password_salt": null, "uuid": null, "token": null, "group_id": null, "plan_id": null, "expired_at": null, "created_at": 1799000000, "balance": 999999}' + chr(10))
        m["files"][0]["rows"] = 2
        m["kinds"]["users"]["exported"] = 2
        expect_reject("duplicate-id", m, f)
        # 11. Target face: missing tables -> fail records,
        # NULL plan_id -> None, bad sqlite path/DSN/out clean.
        with tempfile.TemporaryDirectory() as td:
            d = _P(td)
            tgt = verify.SqliteTarget(str(d / "empty.db"))
            v = verify.Verifier(target=tgt)
            v.check_sentinel({"orphans": {
                "orders_missing_plan": [
                    {"order_id": 1, "missing_plan_id": 9}]}})
            v.check_hidden_plans({}, {"plans": [
                {"id": 1, "show": False}]})
            self.assertTrue(any(c["status"] == "fail"
                                for c in v.checks), v.checks)
            tgt.conn.execute(
                'CREATE TABLE v2_order (id INTEGER, plan_id INTEGER)')
            tgt.conn.execute(
                "INSERT INTO v2_order VALUES (1, NULL)")
            self.assertIsNone(tgt.order_plan(1))
            with self.assertRaises(verify.TargetError):
                verify.SqliteTarget(str(d))  # directory
            with self.assertRaises(verify.TargetError):
                verify.SqliteTarget(str(d / "nope" / "x.db"))
            psql = verify.PsqlTarget(
                "postgresql://u@127.0.0.1:99999/db")
            with self.assertRaises(verify.TargetError):
                psql._session()
            # --out to a directory: clean rc=2, no traceback.
            m, f = base()
            bd = d / "bundle"
            bd.mkdir()
            bundle(bd, m, f)
            code = verify.main(["--bundle", str(bd),
                                "--bundle-only",
                                "--out", str(d)])
            self.assertEqual(code, 2)
        # Extended fuzz: cross-field dirty combos on the base
        # manifest (two fields at once), crashes=0.
        dirty = [None, True, 0, -5, 1.5, "x", [], {}, ["users.jsonl"],
                 "b.jsonl", 2 ** 70]
        paths = [("files", 0, "rows"), ("files", 0, "min_id"),
                 ("files", 0, "kind"), ("files", 0, "path"),
                 ("kinds", "users", "files"),
                 ("kinds", "users", "exported"),
                 ("quarantine", "count"), ("quarantine", "files"),
                 ("retention_cutoffs",)]
        with tempfile.TemporaryDirectory() as td:
            d = _P(td)
            m0, f0 = base()
            bundle(d, m0, f0)
            for p1 in paths:
                for p2 in paths:
                    for dv in dirty:
                        combos += 1
                        m = copy.deepcopy(m0)
                        for path in (p1, p2):
                            cur = m
                            try:
                                for key in path[:-1]:
                                    cur = cur[key]
                                cur[path[-1]] = copy.deepcopy(dv)
                            except (KeyError, IndexError, TypeError):
                                pass
                        (d / "manifest.json").write_text(
                            json.dumps(m))
                        try:
                            _v, loaded, kinds, _i = \
                                verify.load_bundle(d)
                            v = verify.Verifier(target=None)
                            v.check_manifest_integrity(
                                d, loaded, kinds)
                            v.check_tallies(loaded)
                            for kind in sorted(kinds):
                                v.check_kind(
                                    kind, kinds[kind],
                                    (loaded.get("kinds") or {})
                                    .get(kind),
                                    loaded.get("files") or [])
                            v.check_sentinel(loaded)
                            v.check_hidden_plans(loaded, kinds)
                        except verify.BundleError:
                            pass
                        except Exception as exc:  # noqa: BLE001
                            crashes.append(
                                ((p1, p2, repr(dv)[:30]),
                                 type(exc).__name__, str(exc)))
        self.assertGreaterEqual(combos, 900)
        self.maxDiff = None
        self.assertEqual(crashes, [])

    def test_round25_verify_importer_parity(self):
        # D25-P2-1 (`round25_verify_importer_parity`):
        # seventh false-green layer, four shape classes.
        # Every shape below verified PASS before and either
        # aborted the importer or silently dropped rows;
        # all must now fail at load. Accept shapes (empty
        # subscribe declaration, plugins in bundle.json,
        # Step 4 manifest without files[]) must stay green.
        import copy
        import hashlib
        import tempfile
        from pathlib import Path as _P

        def bundle(d, manifest, files):
            for name, content in files.items():
                if isinstance(content, bytes):
                    (d / name).write_bytes(content)
                else:
                    (d / name).write_text(content)
            if isinstance(manifest, (bytes, str)):
                (d / "manifest.json").write_bytes(
                    manifest if isinstance(manifest, bytes)
                    else manifest.encode())
            else:
                (d / "manifest.json").write_text(
                    json.dumps(manifest))

        def sha(text):
            if isinstance(text, str):
                text = text.encode()
            return hashlib.sha256(text).hexdigest()

        user = {"id": 1, "email": "a@example.com",
                "password": "x", "password_algo": None,
                "password_salt": None, "uuid": None,
                "token": None, "group_id": None,
                "plan_id": None, "expired_at": None,
                "created_at": 1799000000, "balance": 100}
        users_text = json.dumps(user) + chr(10)
        plan = {"id": 1, "group_id": 1,
                "transfer_enable": 100, "name": "P",
                "speed_limit": None, "device_limit": None,
                "content": None, "month_price": 100,
                "quarter_price": None,
                "half_year_price": None, "year_price": None,
                "two_year_price": None,
                "three_year_price": None,
                "onetime_price": None, "reset_price": None}

        def base():
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users",
                           "path": "users.jsonl",
                           "sha256": sha(users_text),
                           "rows": 1, "min_id": 1,
                           "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": []},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        crashes = []
        combos = 0

        def expect_reject(label, manifest, files):
            nonlocal combos
            combos += 1
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                bundle(d, manifest, files)
                try:
                    verify.load_bundle(d)
                    crashes.append((label, "FALSE-GREEN"))
                except verify.BundleError:
                    pass
                except Exception as exc:  # noqa: BLE001
                    crashes.append((label,
                                    type(exc).__name__,
                                    str(exc)))

        def expect_accept(label, manifest, files):
            nonlocal combos
            combos += 1
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                bundle(d, manifest, files)
                try:
                    verify.load_bundle(d)
                except Exception as exc:  # noqa: BLE001
                    crashes.append((label, "FALSE-RED",
                                    type(exc).__name__,
                                    str(exc)))

        # Accept: exporter empty subscribe + plugins.
        m, f = base()
        m["kinds"]["subscribe_logs"] = {
            "exported": 0, "files": [], "min_id": None,
            "max_id": None, "dropped_other": 5}
        m["kinds"]["subscribe_abuse"] = {
            "exported": 0, "files": []}
        m["kinds"]["plugins"] = {"exported": 0, "files": []}
        expect_accept("empty-subscribe-plugins", m, f)
        # Accept: Step 4 shape (no files[] key at all).
        m, f = base()
        del m["files"]
        m["kinds"]["users"] = {"count": 1,
                               "file": "users.jsonl",
                               "sha256": sha(users_text)}
        expect_accept("step4-no-files", m, f)

        # Class 1: small kind empty declaration + rows.
        for decl in ({"files": []}, {},
                     {"rows_in_bundle_json": 0},
                     {"exported": 0, "files": []}):
            m, f = base()
            bj = json.dumps({"plans": [plan]})
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            m["kinds"]["plans"] = decl
            expect_reject(f"small-empty-{decl}", m, f)
        m, f = base()
        bj = json.dumps({"settings": {"site_name": "x"}})
        f["bundle.json"] = bj
        m["bundle_json_sha256"] = sha(bj)
        m["kinds"]["settings"] = {"files": []}
        expect_reject("settings-empty-decl", m, f)

        # Class 2: files[] empty beside kind chunk decl.
        m, f = base()
        m["files"] = []
        expect_reject("files-empty-kind-chunks", m, f)
        m, f = base()
        m["files"] = []
        m["quarantine"] = {"count": 1, "files": ["q.jsonl"]}
        f["q.jsonl"] = '{"kind": "users", "reason": "x"}' \
            + chr(10)
        expect_reject("files-empty-quarantine", m, f)

        # Class 3: manifest serde fields.
        for label, mutate in (
                ("version-missing",
                 lambda m: m.pop("bundle_format_version")),
                ("version-1",
                 lambda m: m.update(bundle_format_version=1)),
                ("version-3",
                 lambda m: m.update(bundle_format_version=3)),
                ("version-str",
                 lambda m: m.update(
                     bundle_format_version="2")),
                ("tool-int", lambda m: m.update(tool=123)),
                ("reasons-str",
                 lambda m: m["quarantine"].update(
                     reasons={"x": "1"})),
                ("reasons-neg",
                 lambda m: m["quarantine"].update(
                     reasons={"x": -1})),
                ("kind-exported-str",
                 lambda m: m["kinds"]["users"].update(
                     exported="1")),
                ("kind-sha-int",
                 lambda m: m["kinds"]["users"].update(
                     sha256=5)),
                ("subscribe-exported",
                 lambda m: m["kinds"].update(
                     subscribe_logs={"exported": 3,
                                     "files": []})),
                ("subscribe-file",
                 lambda m: m["kinds"].update(
                     subscribe_logs={"exported": 0,
                                     "file": "s.jsonl"})),
                ("subscribe-sha",
                 lambda m: m["kinds"].update(
                     subscribe_abuse={"exported": 0,
                                      "files": [],
                                      "sha256": "x" * 64})),
                ("plugins-file",
                 lambda m: m["kinds"].update(
                     plugins={"exported": 0,
                              "file": "p.jsonl"})),
        ):
            m, f = base()
            mutate(m)
            expect_reject(label, m, f)
        # Duplicate keys in manifest / bundle.json.
        m, f = base()
        expect_reject(
            "manifest-dup-key",
            '{"bundle_format_version": 2,'
            ' "bundle_format_version": 2, "kinds": {}}', f)
        m, f = base()
        bj = '{"plans": [], "plans": [' \
            + json.dumps(plan) + "]}"
        f["bundle.json"] = bj
        m["bundle_json_sha256"] = sha(bj)
        m["kinds"]["plans"] = {"exported": 1,
                               "files": ["bundle.json"]}
        expect_reject("bundle-dup-key", m, f)

        # Class 3: quarantine row shapes.
        for label, qline in (
                ("q-kind-int", '{"kind": 123, "reason": "x"}'),
                ("q-empty-obj", "{}"),
                ("q-list", "[]"),
                ("q-str", '"x"'),
                ("q-no-reason", '{"kind": "users"}'),
                ("q-empty-kind",
                 '{"kind": "", "reason": "x"}')):
            m, f = base()
            f["q.jsonl"] = qline + chr(10)
            m["quarantine"] = {"count": 1,
                               "files": ["q.jsonl"]}
            m["files"].append(
                {"kind": "quarantine", "path": "q.jsonl",
                 "sha256": sha(f["q.jsonl"]), "rows": 1})
            expect_reject(label, m, f)

        # Class 3: row schema (required + typed fields).
        def with_user(row):
            m, f = base()
            text = json.dumps(row) + chr(10)
            f["users.jsonl"] = text
            m["files"][0]["sha256"] = sha(text)
            return m, f

        for label, row in (
                ("user-no-email",
                 {k: v for k, v in user.items()
                  if k != "email"}),
                ("user-no-password",
                 {k: v for k, v in user.items()
                  if k != "password"}),
                ("user-email-int", dict(user, email=5)),
                ("user-balance-str", dict(user, balance="x")),
                ("user-balance-float",
                 dict(user, balance=1.5)),
                ("user-admin-str", dict(user, is_admin="yes")),
                ("user-expired-str",
                 dict(user, expired_at="soon"))):
            m, f = with_user(row)
            expect_reject(label, m, f)
        for label, prow in (
                ("plan-no-name",
                 {k: v for k, v in plan.items()
                  if k != "name"}),
                ("plan-prices-str",
                 dict(plan, prices="monthly=100")),
                ("plan-prices-float",
                 dict(plan, prices={"monthly": 1.5})),
                ("plan-legacy-price-float",
                 dict(plan, month_price=10.5)),
                ("plan-show-str", dict(plan, show="yes"))):
            m, f = base()
            bj = json.dumps({"plans": [prow]})
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            m["kinds"]["plans"] = {"exported": 1,
                                   "files": ["bundle.json"]}
            expect_reject(label, m, f)
        m, f = base()
        bj = json.dumps({
            "settings": {"site_name": "x"},
            "settings_meta": {"site_name": {"group": 123}}})
        f["bundle.json"] = bj
        m["bundle_json_sha256"] = sha(bj)
        m["kinds"]["settings"] = {"exported": 1,
                                  "files": ["bundle.json"]}
        expect_reject("settings-meta-group-int", m, f)

        # Class 4: encoding layer.
        row2 = dict(user, id=2, email="b@example.com")
        cr_text = json.dumps(user) + chr(13) \
            + json.dumps(row2) + chr(13)
        m, f = base()
        f["users.jsonl"] = cr_text
        m["files"][0].update(sha256=sha(cr_text), rows=2,
                             max_id=2)
        m["kinds"]["users"]["exported"] = 2
        expect_reject("cr-only-lines", m, f)
        for label, prefix in (("nbsp-blank", "\u00a0"),
                              ("fs-prefix", "\x1c"),
                              ("vt-blank", "\x0b")):
            m, f = base()
            text = prefix + chr(10) + users_text
            f["users.jsonl"] = text
            m["files"][0]["sha256"] = sha(text)
            expect_reject(label, m, f)
        # CRLF and ASCII blank lines stay accepted.
        m, f = base()
        text = chr(10) + "  " + chr(13) + chr(10) \
            + json.dumps(user) + chr(13) + chr(10)
        f["users.jsonl"] = text
        m["files"][0]["sha256"] = sha(text)
        expect_accept("crlf-ascii-blank", m, f)

        # Fuzz: dirty manifest field combos, crashes=0 and
        # no false-green on the class shapes above.
        dirty = [None, True, 0, -5, 1.5, "x", [], {},
                 ["users.jsonl"], 2 ** 70]
        paths = [("bundle_format_version",), ("tool",),
                 ("quarantine", "reasons"),
                 ("quarantine", "count"),
                 ("kinds", "users", "exported"),
                 ("kinds", "users", "sha256"),
                 ("files",)]
        with tempfile.TemporaryDirectory() as td:
            d = _P(td)
            m0, f0 = base()
            bundle(d, m0, f0)
            for p1 in paths:
                for dv in dirty:
                    combos += 1
                    m = copy.deepcopy(m0)
                    cur = m
                    for key in p1[:-1]:
                        cur = cur[key]
                    cur[p1[-1]] = copy.deepcopy(dv)
                    (d / "manifest.json").write_text(
                        json.dumps(m))
                    try:
                        verify.load_bundle(d)
                    except verify.BundleError:
                        pass
                    except Exception as exc:  # noqa: BLE001
                        crashes.append(
                            ((p1, repr(dv)[:30]),
                             type(exc).__name__, str(exc)))
        self.assertGreaterEqual(combos, 100)
        self.maxDiff = None
        self.assertEqual(crashes, [])

    def test_round26_verify_importer_parity8(self):
        # D26-P2-1..7 (`round26_verify_importer_parity8`):
        # eighth layer. False-green shapes must reject at
        # load; false-red shapes must accept / pass the
        # integrity checks. 60+ variants, crashes=0.
        import hashlib
        import tempfile
        from pathlib import Path as _P

        def sha(text):
            if isinstance(text, str):
                text = text.encode()
            return hashlib.sha256(text).hexdigest()

        user = {"id": 1, "email": "a@example.com",
                "password": "x", "password_algo": None,
                "password_salt": None, "uuid": None,
                "token": None, "group_id": None,
                "plan_id": None, "expired_at": None,
                "created_at": 1799000000, "balance": 100}
        users_text = json.dumps(user) + chr(10)
        plan = {"id": 1, "group_id": 1,
                "transfer_enable": 100, "name": "P",
                "speed_limit": None, "device_limit": None,
                "content": None, "month_price": 100,
                "quarter_price": None,
                "half_year_price": None, "year_price": None,
                "two_year_price": None,
                "three_year_price": None,
                "onetime_price": None, "reset_price": None}

        def base():
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users",
                           "path": "users.jsonl",
                           "sha256": sha(users_text),
                           "rows": 1, "min_id": 1,
                           "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": []},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        crashes = []
        combos = 0

        def run(manifest, files):
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                for name, content in files.items():
                    (d / name).write_text(content)
                (d / "manifest.json").write_text(
                    json.dumps(manifest))
                return verify.load_bundle(d), d

        def expect_reject(label, manifest, files):
            nonlocal combos
            combos += 1
            try:
                with tempfile.TemporaryDirectory() as td:
                    d = _P(td)
                    for name, content in files.items():
                        (d / name).write_text(content)
                    (d / "manifest.json").write_text(
                        json.dumps(manifest))
                    verify.load_bundle(d)
                crashes.append((label, "FALSE-GREEN"))
            except verify.BundleError:
                pass
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, type(exc).__name__,
                                str(exc)))

        def expect_accept(label, manifest, files):
            nonlocal combos
            combos += 1
            try:
                with tempfile.TemporaryDirectory() as td:
                    d = _P(td)
                    for name, content in files.items():
                        (d / name).write_text(content)
                    (d / "manifest.json").write_text(
                        json.dumps(manifest))
                    return verify.load_bundle(d)
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, "FALSE-RED",
                                type(exc).__name__, str(exc)))
                return None

        def with_users(rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f["users.jsonl"] = text
            m["files"][0].update(sha256=sha(text),
                                 rows=len(rows),
                                 min_id=min(
                                     (r.get("id") or 0)
                                     for r in rows),
                                 max_id=max(
                                     (r.get("id") or 0)
                                     for r in rows))
            m["kinds"]["users"]["exported"] = len(rows)
            return m, f

        def with_small(kind, bj_obj, decl):
            m, f = base()
            bj = json.dumps(bj_obj)
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            m["kinds"][kind] = decl
            return m, f

        # P2-1 declaration priority / unknown fields.
        m, f = base()
        m["kinds"]["subscribe_logs"] = {
            "exported": 0, "count": 5, "files": []}
        expect_reject("subscribe-count-coexist", m, f)
        m, f = base()
        m["kinds"]["users"]["count"] = 999
        expect_reject("users-count-conflict", m, f)
        m, f = base()
        m["kinds"]["users"]["count"] = 1
        expect_accept("users-count-agree", m, f)
        for label, extra in (("kind-rows", {"rows": 5}),
                             ("kind-data", {"data": [{}]}),
                             ("kind-mystery", {"mystery": 1})):
            m, f = base()
            m["kinds"]["subscribe_logs"] = dict(
                {"exported": 0, "files": []}, **extra)
            expect_reject(label, m, f)
        for key in ("subscribe_logs", "users2", "mystery"):
            m, f = with_small(
                "plans", {key: [{"id": 9}]},
                {"exported": 0, "files": ["bundle.json"]})
            expect_reject(f"bundle-unknown-{key}", m, f)
        m, f = with_small(
            "settings",
            {"settings": {"site_name": "x"},
             "settings_meta": {}, "plugins": []},
            {"exported": 1, "files": ["bundle.json"],
             "rows_in_bundle_json": 1})
        expect_accept("bundle-known-extras", m, f)

        # P2-2 uniqueness precheck mirror.
        m, f = with_small(
            "plans", {"plans": [dict(plan, id=0)]},
            {"exported": 1, "files": ["bundle.json"]})
        expect_reject("plan-id-0", m, f)
        m, f = with_small(
            "plans", {"plans": [dict(plan, id=-5)]},
            {"exported": 1, "files": ["bundle.json"]})
        expect_reject("plan-id-neg", m, f)
        u2 = dict(user, id=2, email="A@example.com")
        m, f = with_users([user, u2])
        expect_reject("email-case-dup", m, f)
        u2 = dict(user, id=2, email="b@example.com",
                  uuid="{550E8400-E29B-41D4-A716-446655440000}")
        m, f = with_users(
            [dict(user, uuid="550e8400-e29b-41d4-a716-"
                             "446655440000"), u2])
        expect_reject("uuid-brace-dup", m, f)
        m, f = with_users([dict(user, id=None),
                           dict(user, id=None)])
        expect_reject("noid-email-dup", m, f)
        m, f = with_users(
            [user, dict(user, id=2, email="b@example.com",
                        telegram_id=7),
             dict(user, id=3, email="c@example.com",
                  telegram_id=7)])
        expect_reject("telegram-dup", m, f)
        m, f = with_users(
            [dict(user, telegram_id=0),
             dict(user, id=2, email="b@example.com",
                  telegram_id=0)])
        expect_accept("telegram-zero-ok", m, f)
        m, f = with_users(
            [dict(user, token="a" * 32),
             dict(user, id=2, email="b@example.com",
                  token="a" * 32)])
        expect_reject("token-dup", m, f)
        m, f = with_users([dict(user, email="x" * 60
                                + "@example.com")])
        expect_reject("email-too-long", m, f)
        # trade_no truncation / template name / server key /
        # access token duplicates via chunked/small kinds.
        def with_chunk(kind, rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f[kind + ".jsonl"] = text
            m["files"].append(
                {"kind": kind, "path": kind + ".jsonl",
                 "sha256": sha(text), "rows": len(rows)})
            m["kinds"][kind] = {"exported": len(rows),
                                "files": [kind + ".jsonl"]}
            return m, f
        order = {"id": 1, "user_id": 1, "plan_id": 1,
                 "trade_no": "T" * 40, "total_amount": 1,
                 "status": 0, "created_at": 1799000000}
        m, f = with_chunk(
            "orders", [order, dict(order, id=2,
                                   trade_no="T" * 36 + "ZZ")])
        expect_reject("trade-no-trunc-dup", m, f)
        m, f = with_small(
            "mail_templates",
            {"mail_templates": [
                {"id": 1, "name": "N" * 70},
                {"id": 2, "name": "N" * 64 + "ZZ"}]},
            {"exported": 2, "files": ["bundle.json"]})
        expect_reject("template-name-trunc-dup", m, f)
        m, f = with_small(
            "servers",
            {"servers": [
                {"id": 1, "type": "hysteria2", "code": "c1",
                 "name": "a", "host": "h", "port": "443",
                 "parent_id": None, "rate": None, "rate_bps": None, "sort": None,
                 "server_port": 443,
                 "created_at": 1799000000},
                {"id": 2, "type": "hysteria", "code": "c1",
                 "name": "b", "host": "h", "port": "443",
                 "parent_id": None, "rate": None, "rate_bps": None, "sort": None,
                 "server_port": 443,
                 "created_at": 1799000000}]},
            {"exported": 2, "files": ["bundle.json"]})
        expect_reject("server-type-code-dup", m, f)
        m, f = with_chunk(
            "access_tokens",
            [{"id": 1, "token": "tok", "name": "a"},
             {"id": 2, "token": "tok", "name": "b"}])
        expect_reject("access-token-dup", m, f)

        # P2-3 numeric width.
        for label, mutate in (
                ("version-float",
                 lambda m: m.update(
                     bundle_format_version=2.0)),
                ("min-id-overflow",
                 lambda m: m["kinds"]["users"].update(
                     min_id=2 ** 63)),
                ("max-id-underflow",
                 lambda m: m["kinds"]["users"].update(
                     max_id=-(2 ** 63) - 1)),
                ("files-min-overflow",
                 lambda m: m["files"][0].update(
                     min_id=2 ** 63)),
                ("retention-overflow",
                 lambda m: m.update(retention_cutoffs={
                     "stat_users": 2 ** 63})),
                ("retention-str",
                 lambda m: m.update(retention_cutoffs={
                     "stat_users": "123"}))):
            m, f = base()
            mutate(m)
            expect_reject(label, m, f)
        m, f = base()
        m["retention_cutoffs"] = {"stat_users": 1700000000.9}
        expect_accept("retention-float-trunc", m, f)

        # P2-6 exported_at accepted set.
        for label, value in (
                ("ea-naive", "2026-01-01T00:00:00"),
                ("ea-date", "2026-01-01"),
                ("ea-float", 1700000000.5),
                # Round-28 D28-P2-7: negative epoch inside
                # chrono range is the same instant as its
                # RFC3339 spelling; only out-of-range rejects.
                ("ea-below-range", -62167219201 - 86340),
                ("ea-str", "soon")):
            m, f = base()
            m["exported_at"] = value
            expect_reject(label, m, f)
        for label, value in (
                ("ea-rfc3339", "2026-01-01T00:00:00+08:00"),
                ("ea-z", "2026-01-01T00:00:00Z"),
                ("ea-space", "2026-01-01 00:00:00+00:00"),
                ("ea-negative", -5),
                ("ea-int", 1700000000)):
            m, f = base()
            m["exported_at"] = value
            expect_accept(label, m, f)

        # P2-4 sha shapes (integrity stage).
        def integrity_fails(manifest, files):
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                for name, content in files.items():
                    (d / name).write_text(content)
                (d / "manifest.json").write_text(
                    json.dumps(manifest))
                _v, man, kinds, _i = verify.load_bundle(d)
                v = verify.Verifier(target=None)
                v.check_manifest_integrity(d, man, kinds)
                return [c for c in v.checks
                        if c["status"] == "fail"]
        combos += 1
        m, f = with_small(
            "plans", {"plans": [plan]},
            {"exported": 1, "files": ["bundle.json"],
             "sha256": "0" * 64})
        if not integrity_fails(m, f):
            crashes.append(("small-wrong-sha", "FALSE-GREEN"))
        combos += 1
        m, f = base()
        m["files"][0]["sha256"] = sha(users_text).upper()
        if integrity_fails(m, f):
            crashes.append(("sha-uppercase", "FALSE-RED"))
        combos += 1
        m, f = base()
        m["files"].append({"kind": "plans",
                           "path": "bundle.json",
                           "sha256": "0" * 64, "rows": 0})
        if integrity_fails(m, f):
            crashes.append(("files-bundle-entry",
                            "FALSE-RED"))
        m, f = with_small(
            "plans", {"plans": [plan]},
            {"exported": 1, "files": [],
             "file": "bundle.json",
             "rows_in_bundle_json": 1})
        expect_accept("small-file-singular", m, f)
        # plugins declaration: load + main-stage exemption
        # is covered by expect_accept here and the main()
        # skip; quarantine single-file sha inheritance is
        # importer-side (ops_cli), verify accepts the shape.
        m, f = base()
        m["kinds"]["plugins"] = {"exported": 0, "files": []}
        expect_accept("plugins-decl", m, f)
        m, f = base()
        qtext = '{"kind": "users", "reason": "x"}' + chr(10)
        f["q.jsonl"] = qtext
        del m["files"]
        m["kinds"]["users"] = {"count": 1,
                               "file": "users.jsonl",
                               "sha256": sha(users_text)}
        m["quarantine"] = {"count": 1,
                           "files": ["q.jsonl"],
                           "sha256": sha(qtext)}
        expect_accept("quarantine-files-single-sha", m, f)

        # P2-5 settings raw count semantics.
        settings3 = {"Site_Name": "a", "site_name": "b",
                     " SITE_NAME ": "c"}
        m, f = with_small(
            "settings", {"settings": settings3},
            {"exported": 1, "files": ["bundle.json"],
             "rows_in_bundle_json": 3})
        combos += 1
        if integrity_fails(m, f):
            crashes.append(("settings-raw-3", "FALSE-RED"))
        m, f = with_small(
            "settings", {"settings": settings3},
            {"exported": 1, "files": ["bundle.json"],
             "rows_in_bundle_json": 1})
        combos += 1
        if not integrity_fails(m, f):
            crashes.append(("settings-raw-1",
                            "FALSE-GREEN"))

        # P2-7 chunked derived mirrors.
        m, f = with_chunk(
            "gift_card_usages",
            [{"id": 1, "code_id": 1, "template_id": 1,
              "user_id": 1, "multiplier_applied": 1.5,
              "created_at": 1799000000}])
        out = expect_accept("gift-multiplier", m, f)
        combos += 1
        if not out or out[2]["gift_card_usages"][0].get(
                "multiplier_bps") != 15000:
            crashes.append(("gift-multiplier-bps", out))
        m, f = with_chunk(
            "machine_load_history",
            [{"id": 1, "machine_id": 1, "cpu": 150.0,
              "recorded_at": 1799000000,
              "created_at": 1799000000}])
        out = expect_accept("load-cpu", m, f)
        combos += 1
        if not out or out[2]["machine_load_history"][0].get(
                "cpu_bps") != 10000:
            crashes.append(("load-cpu-bps", out))
        m, f = with_chunk(
            "stat_users",
            [{"id": 1, "user_id": 1, "server_rate": 1.5,
              "u": 1, "d": 2, "record_type": "d",
              "record_at": 1799000000,
              "created_at": 1799000000}])
        out = expect_accept("stat-rate", m, f)
        combos += 1
        if not out or out[2]["stat_users"][0].get(
                "server_rate_bps") != 15000:
            crashes.append(("stat-rate-bps", out))
        m, f = with_users([dict(user, last_login_ip=2130706433)])
        out = expect_accept("user-chunked-defaults", m, f)
        combos += 1
        row = out[2]["users"][0] if out else {}
        if row.get("last_login_ip") != "127.0.0.1" \
                or row.get("banned") is not False \
                or row.get("commission_auto_check") is not True:
            crashes.append(("user-chunked-mirror", row))

        # Extra variants to clear the 60-shape floor.
        m, f = base()
        m["kinds"]["subscribe_abuse"] = {
            "exported": 0, "rows_in_bundle_json": 3,
            "files": []}
        expect_reject("subscribe-rows-bj", m, f)
        m, f = with_users(
            [dict(user, uuid="NOT-A-UUID"),
             dict(user, id=2, email="b@example.com",
                  uuid="not-a-uuid")])
        expect_reject("uuid-invalid-case-dup", m, f)
        m, f = with_small(
            "servers",
            {"servers": [
                {"id": 1, "type": "vless", "code": " ",
                 "name": "a", "host": "h", "port": "443",
                 "parent_id": None, "rate": None, "rate_bps": None, "sort": None,
                 "server_port": 443,
                 "created_at": 1799000000},
                {"id": 2, "type": "vless", "code": " ",
                 "name": "b", "host": "h", "port": "443",
                 "parent_id": None, "rate": None, "rate_bps": None, "sort": None,
                 "server_port": 443,
                 "created_at": 1799000000}]},
            {"exported": 2, "files": ["bundle.json"]})
        expect_accept("server-blank-code-ok", m, f)
        m, f = with_chunk(
            "gift_card_usages",
            [{"id": 1, "code_id": 1, "template_id": 1,
              "user_id": 1, "created_at": 1799000000}])
        out = expect_accept("gift-no-multiplier", m, f)
        combos += 1
        if not out or out[2]["gift_card_usages"][0].get(
                "multiplier_bps") != 10000:
            crashes.append(("gift-default-bps", out))
        m, f = with_chunk(
            "machine_load_history",
            [{"id": 1, "machine_id": 1, "cpu": -5.0,
              "recorded_at": 1799000000,
              "created_at": 1799000000}])
        out = expect_accept("load-cpu-negative", m, f)
        combos += 1
        if not out or out[2]["machine_load_history"][0].get(
                "cpu_bps") != 0:
            crashes.append(("load-cpu-neg-bps", out))
        m, f = with_small(
            "plans", {"plans": [plan, dict(plan)]},
            {"exported": 2, "files": ["bundle.json"]})
        expect_reject("plan-dup-id", m, f)
        m, f = base()
        m["exported_at"] = "2026-01-01T00:00:00.123456+00:00"
        expect_accept("ea-fractional", m, f)
        m, f = base()
        m["retention_cutoffs"] = {"stat_users": None}
        expect_accept("retention-null", m, f)

        self.assertGreaterEqual(combos, 60)
        self.maxDiff = None
        self.assertEqual(crashes, [])

    def test_round27_verify_importer_parity9(self):
        # D27-P2-1..7 (`round27_verify_importer_parity9`):
        # ninth layer, 50+ variants, crashes=0.
        import hashlib
        import tempfile
        from pathlib import Path as _P

        def sha(text):
            if isinstance(text, str):
                text = text.encode()
            return hashlib.sha256(text).hexdigest()

        user = {"id": 1, "email": "a@example.com",
                "password": "x", "password_algo": None,
                "password_salt": None, "uuid": None,
                "token": None, "group_id": None,
                "plan_id": None, "expired_at": None,
                "created_at": 1799000000, "balance": 100}
        users_text = json.dumps(user) + chr(10)
        plan = {"id": 1, "group_id": 1,
                "transfer_enable": 100, "name": "P",
                "speed_limit": None, "device_limit": None,
                "content": None, "month_price": 100,
                "quarter_price": None,
                "half_year_price": None, "year_price": None,
                "two_year_price": None,
                "three_year_price": None,
                "onetime_price": None, "reset_price": None}

        def base():
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users",
                           "path": "users.jsonl",
                           "sha256": sha(users_text),
                           "rows": 1, "min_id": 1,
                           "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": []},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        crashes = []
        combos = 0

        def expect_reject(label, manifest, files):
            nonlocal combos
            combos += 1
            try:
                with tempfile.TemporaryDirectory() as td:
                    d = _P(td)
                    for name, content in files.items():
                        (d / name).write_text(content)
                    (d / "manifest.json").write_text(
                        json.dumps(manifest))
                    verify.load_bundle(d)
                crashes.append((label, "FALSE-GREEN"))
            except verify.BundleError:
                pass
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, type(exc).__name__,
                                str(exc)))

        def expect_accept(label, manifest, files):
            nonlocal combos
            combos += 1
            try:
                with tempfile.TemporaryDirectory() as td:
                    d = _P(td)
                    for name, content in files.items():
                        (d / name).write_text(content)
                    (d / "manifest.json").write_text(
                        json.dumps(manifest))
                    return verify.load_bundle(d)
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, "FALSE-RED",
                                type(exc).__name__, str(exc)))
                return None

        def check(label, cond, detail=None):
            nonlocal combos
            combos += 1
            if not cond:
                crashes.append((label, detail))

        def with_users(rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f["users.jsonl"] = text
            m["files"][0].update(sha256=sha(text),
                                 rows=len(rows),
                                 min_id=min(
                                     (r.get("id") or 0)
                                     for r in rows),
                                 max_id=max(
                                     (r.get("id") or 0)
                                     for r in rows))
            m["kinds"]["users"]["exported"] = len(rows)
            return m, f

        def with_small(kind, bj_obj, decl):
            m, f = base()
            bj = json.dumps(bj_obj)
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            m["kinds"][kind] = decl
            return m, f

        def with_chunk(kind, rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f[kind + ".jsonl"] = text
            m["files"].append(
                {"kind": kind, "path": kind + ".jsonl",
                 "sha256": sha(text), "rows": len(rows)})
            m["kinds"][kind] = {"exported": len(rows),
                                "files": [kind + ".jsonl"]}
            return m, f

        def small_decl(n):
            return {"exported": n, "files": ["bundle.json"]}

        # P2-1 double-write / unknown keys / declared counts.
        m, f = base()
        m["mystery_top"] = [{"id": 1}]
        expect_reject("top-unknown", m, f)
        m, f = base()
        m["files"][0]["mystery"] = 1
        expect_reject("files-entry-unknown", m, f)
        m, f = base()
        m["quarantine"]["mystery"] = 1
        expect_reject("quarantine-unknown", m, f)
        m, f = base()
        m["orphans"] = {"mystery": []}
        expect_reject("orphans-unknown", m, f)
        m, f = base()
        qtext = '{"kind": "users", "reason": "x"}' + chr(10)
        f["q.jsonl"] = qtext
        m["files"].append({"kind": "quarantine",
                           "path": "q.jsonl",
                           "sha256": sha(qtext), "rows": 1})
        m["quarantine"] = {"count": 1, "files": ["q.jsonl"],
                           "file": "q.jsonl"}
        expect_reject("quarantine-double-write", m, f)
        m, f = with_small(
            "plans", {"plans": [plan]},
            {"exported": 1, "files": ["bundle.json"],
             "file": "x.jsonl"})
        expect_reject("small-file-divergent", m, f)
        m, f = base()
        m["kinds"]["users"]["file"] = "other.jsonl"
        expect_reject("kind-file-divergent", m, f)
        m, f = base()
        m["kinds"]["users"]["file"] = "users.jsonl"
        expect_accept("kind-file-identical", m, f)
        m, f = base()
        m["kinds"]["plugins"] = {"exported": 5, "files": []}
        expect_reject("plugins-declared-5", m, f)
        m, f = with_small(
            "plugins", {"plugins": [{"id": 1}]},
            {"exported": 1, "files": []})
        expect_accept("plugins-declared-match", m, f)
        m, f = base()
        m["kinds"]["subscribe_logs"] = {
            "source": 5, "exported": 0, "files": []}
        expect_reject("subscribe-source-unaccounted", m, f)
        m, f = base()
        m["kinds"]["subscribe_logs"] = {
            "source": 5, "exported": 0, "dropped_other": 5,
            "files": []}
        expect_accept("subscribe-source-accounted", m, f)

        # P2-2 exported_at chrono grammar.
        for label, value in (
                ("ea-leading-space",
                 " 2026-01-01T00:00:00+00:00"),
                ("ea-trailing-space",
                 "2026-01-01T00:00:00+00:00 "),
                ("ea-no-seconds", "2026-01-01T00:00+00:00"),
                ("ea-offset-nocolon",
                 "2026-01-01T00:00:00+0000"),
                ("ea-offset-seconds",
                 "2026-01-01T00:00:00+00:00:00"),
                ("ea-comma-frac",
                 "2026-01-01T00:00:00,5+00:00"),
                ("ea-bad-date", "2026-02-30T00:00:00Z"),
                ("ea-bad-offset", "2026-01-01T00:00:00+24:00")):
            m, f = base()
            m["exported_at"] = value
            expect_reject(label, m, f)
        for label, value in (
                ("ea-lower-tz", "2026-01-01t00:00:00z"),
                ("ea-space-sep", "2026-01-01 00:00:00+00:00"),
                ("ea-frac", "2026-01-01T00:00:00.123+08:00")):
            m, f = base()
            m["exported_at"] = value
            expect_accept(label, m, f)

        # P2-3 owner-map duplicates + probe rewrite mirror.
        m, f = with_small(
            "invite_codes",
            {"invite_codes": [
                {"id": 1, "user_id": 1, "code": "C" * 32},
                {"id": 2, "user_id": 1,
                 "code": "C" * 32 + "ZZ"}]},
            small_decl(2))
        expect_reject("invite-code-trunc-dup", m, f)
        m, f = with_chunk(
            "gift_card_codes",
            [{"id": 1, "template_id": 1, "code": "G" * 32},
             {"id": 2, "template_id": 1,
              "code": "G" * 32 + "ZZ"}])
        expect_reject("gift-code-trunc-dup", m, f)
        m, f = with_small(
            "payments",
            {"payments": [
                {"id": 1, "uuid": " u-1 ", "payment": "epay",
                 "name": "a"},
                {"id": 2, "uuid": "u-1", "payment": "epay",
                 "name": "b"}]},
            small_decl(2))
        expect_reject("payment-uuid-trim-dup", m, f)
        m, f = with_small(
            "server_machines",
            {"server_machines": [
                {"id": 1, "name": "a", "token": " t "},
                {"id": 2, "name": "b", "token": "t"}]},
            small_decl(2))
        expect_reject("machine-token-trim-dup", m, f)
        coupon = {"id": 1, "code": "SAVE", "name": "n",
                  "type": 1, "value": 100}
        m, f = with_small(
            "coupons",
            {"coupons": [coupon, dict(coupon, id=2)]},
            small_decl(2))
        out = expect_accept("coupon-dup-probe", m, f)
        codes = {r["id"]: r["code"]
                 for r in out[2]["coupons"]} if out else {}
        check("coupon-probe-newest-keeps",
              codes.get(2) == "SAVE"
              and codes.get(1) == "SAVE-dup-1", codes)
        order = {"id": 1, "user_id": 1, "plan_id": 1,
                 "payment_id": 7, "type": 1,
                 "period": "monthly", "trade_no": "T1",
                 "callback_no": "cb-1", "status": 0,
                 "created_at": 1799000000}
        m, f = with_chunk(
            "orders",
            [order, dict(order, id=2, trade_no="T2")])
        out = expect_accept("callback-dup-probe", m, f)
        cbs = {r["id"]: r["callback_no"]
               for r in out[2]["orders"]} if out else {}
        check("callback-probe-ascending",
              cbs.get(1) == "cb-1"
              and cbs.get(2) == "cb-1-dup-2", cbs)

        # P2-4 email IDNA / credential stored form.
        m, f = with_users(
            [dict(user, email="a@münchen.de"),
             dict(user, id=2,
                  email="a@xn--mnchen-3ya.de")])
        expect_reject("email-idna-dup", m, f)
        m, f = with_users(
            [dict(user, email="a@example.com"),
             dict(user, id=2, email="a@ example.com")])
        expect_reject("email-domain-space-dup", m, f)
        m, f = with_users([dict(user, email="İ@EXAMPLE.COM")])
        out = expect_accept("email-unicode-local", m, f)
        check("email-stored-form",
              bool(out) and out[2]["users"][0]["email"]
              == "i̇@example.com",
              out[2]["users"][0].get("email") if out else None)
        m, f = with_users(
            [dict(user, email="a" * 47 + "@münchen.de")])
        expect_reject("email-idna-too-long", m, f)
        m, f = with_users([dict(
            user,
            uuid=" {550E8400-E29B-41D4-A716-446655440000} ",
            token=" " + "AB" * 16 + " ")])
        out = expect_accept("credential-stored-form", m, f)
        row = out[2]["users"][0] if out else {}
        check("uuid-token-trimmed",
              row.get("uuid")
              == "550e8400-e29b-41d4-a716-446655440000"
              and row.get("token") == "AB" * 16, row)

        # P2-5 enums + bundle-internal FK.
        m, f = with_small(
            "coupons", {"coupons": [dict(coupon, type=3)]},
            small_decl(1))
        expect_reject("coupon-type-enum", m, f)
        m, f = with_chunk(
            "orders", [dict(order, period="bogus",
                            callback_no=None)])
        expect_reject("order-period-enum", m, f)
        m, f = with_chunk(
            "orders", [dict(order, type=9, callback_no=None)])
        expect_reject("order-type-enum", m, f)
        m, f = with_chunk(
            "orders", [dict(order, status=9,
                            callback_no=None)])
        expect_reject("order-status-enum", m, f)
        m, f = with_chunk(
            "orders", [dict(order, commission_status=9,
                            callback_no=None)])
        expect_reject("order-commission-enum", m, f)
        m, f = with_small(
            "gift_card_templates",
            {"gift_card_templates": [
                {"id": 1, "name": "g", "type": 11,
                 "admin_id": 1,
                 "rewards": {"balance": 1}}]},
            small_decl(1))
        expect_reject("gift-template-type-enum", m, f)
        m, f = with_chunk(
            "gift_card_codes",
            [{"id": 1, "template_id": 1, "code": "x",
              "status": 9}])
        expect_reject("gift-code-status-enum", m, f)
        m, f = with_chunk(
            "tickets",
            [{"id": 1, "user_id": 1, "subject": "s",
              "status": 9}])
        expect_reject("ticket-status-enum", m, f)
        m, f = with_chunk(
            "tickets",
            [{"id": 1, "user_id": 1, "subject": "s",
              "reply_status": 9}])
        expect_reject("ticket-reply-enum", m, f)
        m, f = with_small(
            "invite_codes",
            {"invite_codes": [
                {"id": 1, "user_id": 99, "code": "x"}]},
            small_decl(1))
        expect_reject("invite-fk-dangling", m, f)
        m, f = with_chunk(
            "orders", [dict(order, user_id=99,
                            callback_no=None)])
        expect_reject("order-user-fk-dangling", m, f)
        m, f = with_small(
            "plans",
            {"plans": [plan],
             "server_groups": [
                 {"id": 2, "name": "g",
                  "created_at": 1799000000,
                  "updated_at": 1799000000}]},
            small_decl(1))
        m["kinds"]["server_groups"] = small_decl(1)
        expect_reject("plan-group-fk-dangling", m, f)
        m, f = with_chunk(
            "ticket_messages",
            [{"id": 1, "user_id": 1, "ticket_id": 99,
              "message": "hi"}])
        # tickets kind absent: target may hold it, accept.
        expect_accept("ticket-fk-parent-absent", m, f)

        # P2-6 truncation / clamp / defaults mirror.
        m, f = with_chunk(
            "orders",
            [dict(order, trade_no="T" * 40,
                  callback_no="C" * 300)])
        out = expect_accept("order-trunc", m, f)
        row = out[2]["orders"][0] if out else {}
        check("order-trunc-form",
              len(row.get("trade_no") or "") == 36
              and len(row.get("callback_no") or "") == 255,
              row)
        m, f = with_chunk(
            "tickets",
            [{"id": 1, "user_id": 1,
              "subject": "S" * 300, "level": -3}])
        out = expect_accept("ticket-trunc-clamp", m, f)
        row = out[2]["tickets"][0] if out else {}
        check("ticket-form",
              len(row.get("subject") or "") == 255
              and row.get("level") == 0
              and row.get("status") == 0, row)
        m, f = with_chunk(
            "mail_logs",
            [{"id": 1, "email": "e" * 70,
              "subject": "s" * 300,
              "template_name": "t" * 70}])
        out = expect_accept("mail-log-trunc", m, f)
        row = out[2]["mail_logs"][0] if out else {}
        check("mail-log-form",
              len(row.get("email") or "") == 64
              and len(row.get("subject") or "") == 255
              and len(row.get("template_name") or "") == 64,
              row)
        m, f = with_small(
            "coupons",
            {"coupons": [dict(coupon, code="C" * 70,
                              name="N" * 300, type=2,
                              value=150)]},
            small_decl(1))
        out = expect_accept("coupon-trunc-clamp", m, f)
        row = out[2]["coupons"][0] if out else {}
        check("coupon-form",
              len(row.get("code") or "") == 64
              and len(row.get("name") or "") == 255
              and row.get("value") == 100, row)
        m, f = with_chunk(
            "stats",
            [{"id": 1, "order_count": -1,
              "order_total": -5, "record_type": "d",
              "record_at": 1799000000}])
        out = expect_accept("stats-clamp", m, f)
        row = out[2]["stats"][0] if out else {}
        check("stats-form",
              row.get("order_count") == 0
              and row.get("order_total") == 0, row)
        m, f = with_chunk(
            "stat_users",
            [{"id": 1, "user_id": 1, "u": -1, "d": -2,
              "record_type": "d",
              "record_at": 1799000000}])
        out = expect_accept("stat-users-clamp", m, f)
        row = out[2]["stat_users"][0] if out else {}
        check("stat-users-form",
              row.get("u") == 0 and row.get("d") == 0, row)
        m, f = with_chunk(
            "machine_load_history",
            [{"id": 1, "machine_id": 1, "mem_total": -1,
              "net_in_speed": -2.5, "net_out_speed": 2.5,
              "recorded_at": 1799000000}])
        out = expect_accept("load-clamp", m, f)
        row = out[2]["machine_load_history"][0] if out else {}
        check("load-form",
              row.get("mem_total") == 0
              and row.get("net_in_speed") == 0
              and row.get("net_out_speed") == 3, row)
        m, f = with_chunk(
            "gift_card_usages",
            [{"id": 1, "code_id": 1, "template_id": 1,
              "user_id": 1, "multiplier_applied": 300000.0,
              "ip_address": "i" * 200}])
        out = expect_accept("gift-usage-wrap", m, f)
        row = out[2]["gift_card_usages"][0] if out else {}
        check("gift-usage-form",
              row.get("multiplier_bps") == 3000000000 - 2 ** 32
              and len(row.get("ip_address") or "") == 128,
              row)
        m, f = with_chunk(
            "commission_logs",
            [{"id": 1, "invite_user_id": 1, "user_id": 1,
              "trade_no": "T" * 40}])
        out = expect_accept("commission-trunc", m, f)
        row = out[2]["commission_logs"][0] if out else {}
        check("commission-form",
              len(row.get("trade_no") or "") == 36, row)
        m, f = with_small(
            "notices",
            {"notices": [{"id": 1, "title": "t" * 300,
                          "content": "c",
                          "img_url": "u" * 600}]},
            small_decl(1))
        out = expect_accept("notice-trunc", m, f)
        row = out[2]["notices"][0] if out else {}
        check("notice-form",
              len(row.get("title") or "") == 255
              and len(row.get("img_url") or "") == 512, row)
        m, f = with_small(
            "knowledge",
            {"knowledge": [{"id": 1,
                            "language": "l" * 20,
                            "category": "c" * 300,
                            "title": "t" * 300,
                            "body": "b"}]},
            small_decl(1))
        out = expect_accept("knowledge-trunc", m, f)
        row = out[2]["knowledge"][0] if out else {}
        check("knowledge-form",
              len(row.get("language") or "") == 16
              and len(row.get("category") or "") == 255,
              row)
        m, f = with_chunk(
            "gift_card_codes",
            [{"id": 1, "template_id": 1,
              "code": "c" * 40, "batch_id": "b" * 40,
              "usage_count": -1, "max_usage": -1}])
        out = expect_accept("gift-code-trunc-clamp", m, f)
        row = out[2]["gift_card_codes"][0] if out else {}
        check("gift-code-form",
              len(row.get("code") or "") == 32
              and len(row.get("batch_id") or "") == 32
              and row.get("usage_count") == 0
              and row.get("max_usage") == 0
              and row.get("status") == 0, row)

        # P2-7 timestamp range mirror.
        for label, value in (("ts-negative", -5),
                             ("ts-zero", 0),
                             ("ts-year-10000", 253402300800),
                             ("ts-i64max", 2 ** 63 - 1)):
            m, f = with_users([dict(user, created_at=value)])
            out = expect_accept(label, m, f)
            check(label + "-none",
                  bool(out) and out[2]["users"][0].get(
                      "created_at") is None,
                  out[2]["users"][0] if out else None)
        m, f = with_users(
            [dict(user, created_at=253402300799)])
        out = expect_accept("ts-max-ok", m, f)
        check("ts-max-kept",
              bool(out) and out[2]["users"][0].get(
                  "created_at") == 253402300799, out)

        self.assertGreaterEqual(combos, 50)
        self.maxDiff = None
        self.assertEqual(crashes, [])

    def test_round28_verify_importer_parity10(self):
        # D28-P2-1..8 (`round28_verify_importer_parity10`):
        # IDNA UTS-46, varchar/NUL, CHECK, skip/merge,
        # empty unique keys, manifest sub-objects,
        # exported_at chrono, scrub + dup-key narrowing.
        import hashlib
        import tempfile
        from pathlib import Path as _P

        def sha(text):
            if isinstance(text, str):
                text = text.encode()
            return hashlib.sha256(text).hexdigest()

        user = {"id": 1, "email": "a@example.com",
                "password": "x", "password_algo": None,
                "password_salt": None, "uuid": None,
                "token": None, "group_id": None,
                "plan_id": None, "expired_at": None,
                "created_at": 1799000000, "balance": 100}
        users_text = json.dumps(user) + chr(10)
        plan = {"id": 1, "group_id": 1,
                "transfer_enable": 100, "name": "P",
                "speed_limit": None, "device_limit": None,
                "content": None, "month_price": 100,
                "quarter_price": None,
                "half_year_price": None, "year_price": None,
                "two_year_price": None,
                "three_year_price": None,
                "onetime_price": None, "reset_price": None}

        def base():
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users",
                           "path": "users.jsonl",
                           "sha256": sha(users_text),
                           "rows": 1, "min_id": 1,
                           "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": [],
                               "reasons": {}},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        crashes = []
        combos = 0

        def run(manifest, files, raw_manifest=None):
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                for name, content in files.items():
                    (d / name).write_text(content)
                (d / "manifest.json").write_text(
                    raw_manifest if raw_manifest is not None
                    else json.dumps(manifest))
                return verify.load_bundle(d)

        def expect_reject(label, manifest, files,
                          raw_manifest=None):
            nonlocal combos
            combos += 1
            try:
                run(manifest, files, raw_manifest)
                crashes.append((label, "FALSE-GREEN"))
            except verify.BundleError:
                pass
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, type(exc).__name__,
                                str(exc)))

        def expect_accept(label, manifest, files,
                          raw_manifest=None):
            nonlocal combos
            combos += 1
            try:
                return run(manifest, files, raw_manifest)
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, "FALSE-RED",
                                type(exc).__name__, str(exc)))
                return None

        def check(label, cond, detail=None):
            nonlocal combos
            combos += 1
            if not cond:
                crashes.append((label, detail))

        def with_users(rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f["users.jsonl"] = text
            m["files"][0].update(
                sha256=sha(text), rows=len(rows),
                min_id=min(r["id"] for r in rows),
                max_id=max(r["id"] for r in rows))
            m["kinds"]["users"]["exported"] = len(rows)
            return m, f

        def with_small(kind, bj_obj, decl):
            m, f = base()
            bj = bj_obj if isinstance(bj_obj, str) \
                else json.dumps(bj_obj)
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            m["kinds"][kind] = decl
            return m, f

        def with_chunk(kind, rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f[kind + ".jsonl"] = text
            ids = [r["id"] for r in rows]
            m["files"].append(
                {"kind": kind, "path": kind + ".jsonl",
                 "sha256": sha(text), "rows": len(rows),
                 "min_id": min(ids), "max_id": max(ids)})
            m["kinds"][kind] = {
                "exported": len(rows),
                "files": [kind + ".jsonl"],
                "min_id": min(ids), "max_id": max(ids)}
            return m, f

        def small_decl(n):
            return {"exported": n, "files": ["bundle.json"]}

        # P2-1 IDNA non-transitional.
        m, f = with_users(
            [dict(user, email="a@faß.de"),
             dict(user, id=2, email="a@xn--fa-hia.de")])
        expect_reject("idna-fass-puny-dup", m, f)
        m, f = with_users(
            [dict(user, email="a@faß.de"),
             dict(user, id=2, email="a@fass.de")])
        expect_reject("idna-fass-fass-distinct", m, f)  # round29 both-reject
        m, f = with_users(
            [dict(user, email="a@ς.de"),
             dict(user, id=2, email="a@xn--3xa.de")])
        expect_reject("idna-sigma-puny-dup", m, f)
        m, f = with_users(
            [dict(user, email="a@a\u200db.de"),
             dict(user, id=2, email="a@ab.de")])
        expect_reject("idna-zwj-fallback-distinct", m, f)  # round29 both-reject
        m, f = with_users([dict(user, email="a@ẞ.de")])
        expect_reject("idna-capital-sharp", m, f)  # round29

        # P2-2 varchar / NUL, P2-3 CHECK.
        m, f = with_small(
            "plans", {"plans": [dict(plan, name="x" * 256)]},
            small_decl(1))
        expect_reject("varchar-plan-name", m, f)
        m, f = with_users([dict(user, remarks="a\x00b")])
        expect_reject("nul-remarks", m, f)
        m, f = with_users([dict(user, balance=-1)])
        expect_reject("check-user-balance", m, f)
        order = {"id": 1, "user_id": 1, "plan_id": 1,
                 "type": 1, "period": "monthly",
                 "trade_no": "T1", "total_amount": -1,
                 "created_at": 1799000000}
        m, f = with_chunk("orders", [order])
        expect_reject("check-order-total", m, f)

        # P2-4 skip / merge mirror.
        m, f = with_users([dict(user, email="  ")])
        expect_reject("skip-empty-email", m, f)
        m, f = with_chunk("stats", [
            {"id": 2, "record_at": 1799000000,
             "record_type": "D", "order_count": 3,
             "transfer_used_total": "10"},
            {"id": 1, "record_at": 1799000000,
             "record_type": "d", "order_count": 4,
             "transfer_used_total": 5}])
        out = expect_accept("aggregate-stats", m, f)
        rows = out[2]["stats"] if out else []
        check("aggregate-stats-form",
              len(rows) == 1 and rows[0]["id"] == 1
              and rows[0]["order_count"] == 7
              and rows[0]["transfer_used_total"] == 15
              and rows[0]["record_type"] == "d", rows)
        m, f = with_chunk("stat_users", [
            {"id": 5, "user_id": 1, "u": 3, "d": 4,
             "record_type": "d", "record_at": 1799000000},
            {"id": 6, "user_id": 1, "u": 10, "d": 20,
             "record_type": "D", "record_at": 1799000000}])
        out = expect_accept("aggregate-stat-users", m, f)
        rows = out[2]["stat_users"] if out else []
        check("aggregate-stat-users-form",
              len(rows) == 1 and rows[0]["u"] == 13
              and rows[0]["server_rate_bps"] == 10000, rows)
        m, f = with_chunk("stats", [
            {"id": 1, "record_at": 1799000000,
             "record_type": "x"}])
        expect_reject("skip-record-type", m, f)
        m, f = with_chunk("stats", [
            {"id": 1, "record_type": "d"}])
        expect_reject("skip-missing-record-at", m, f)
        m, f = with_chunk("stat_users", [
            {"id": 1, "user_id": 99, "u": 1, "d": 1,
             "record_type": "d", "record_at": 1799000000}])
        expect_reject("skip-ownerless-stat-user", m, f)
        m, f = with_chunk("access_tokens", [
            {"id": 1, "tokenable_type": "App\\Models\\Admin",
             "tokenable_id": 1, "name": "n", "token": "t"}])
        expect_reject("skip-non-user-token", m, f)
        m, f = with_chunk("stat_users", [
            {"id": 1, "user_id": 1, "u": 1, "d": 1,
             "record_type": "d", "record_at": 1700000000}])
        m["retention_cutoffs"] = {"stat_users": 1800000000}
        expect_reject("skip-retention-explicit", m, f)

        # P2-5 empty unique keys.
        m, f = with_small(
            "invite_codes",
            {"invite_codes": [
                {"id": 1, "user_id": 1, "code": ""},
                {"id": 2, "user_id": 1, "code": ""}]},
            small_decl(2))
        expect_reject("empty-invite-dup", m, f)
        m, f = with_small(
            "invite_codes",
            {"invite_codes": [
                {"id": 1, "user_id": 1, "code": ""}]},
            small_decl(1))
        expect_accept("empty-invite-single", m, f)
        m, f = with_chunk("access_tokens", [
            {"id": 1, "tokenable_type": "App\\Models\\User",
             "tokenable_id": 1, "name": "n", "token": "  "}])
        expect_reject("empty-access-token", m, f)

        # P2-6 manifest sub-objects.
        for label, mutate in (
                ("latest-run-garbage",
                 lambda m: m["kinds"]["users"].update(
                     latest_run={"source": 1, "bogus": 1})),
                ("aggregation-unknown",
                 lambda m: m["kinds"]["users"].update(
                     aggregation={"bogus": 1})),
                ("source-money-bad",
                 lambda m: m["kinds"]["users"].update(
                     source_money={"monthly": 1})),
                ("warnings-garbage",
                 lambda m: m.update(warnings={"a": "x"})),
                ("rewrites-unknown",
                 lambda m: m.update(
                     rewrites={"bogus": []})),
                ("retention-unknown-kind",
                 lambda m: m.update(
                     retention_cutoffs={"bogus": 1})),
                ("orphan-entry-garbage",
                 lambda m: m.update(orphans={
                     "orders_missing_plan": [{"bogus": 1}]})),
                ("orphan-double-spelling",
                 lambda m: m.update(
                     orphans={"orders_missing_plan": [
                         {"order_id": 1,
                          "missing_plan_id": 9}]},
                     orphan_plan_orders=[
                         {"order_id": 1, "old_plan_id": 9}])),
                ("kinds-min-max-mismatch",
                 lambda m: m["kinds"]["users"].update(
                     min_id=99)),
                ("quarantine-reasons-sum",
                 lambda m: m.update(quarantine={
                     "count": 2, "files": [],
                     "reasons": {"x": 1}}))):
            m, f = base()
            mutate(m)
            expect_reject(label, m, f)
        # Quarantine histogram vs actual rows.
        m, f = base()
        qtext = json.dumps(
            {"kind": "users", "reason": "x"}) + chr(10)
        f["q.jsonl"] = qtext
        m["files"].append(
            {"kind": "quarantine", "path": "q.jsonl",
             "sha256": sha(qtext), "rows": 1})
        m["quarantine"] = {"count": 1, "files": ["q.jsonl"],
                           "reasons": {"y": 1}}
        expect_reject("quarantine-histogram", m, f)
        m, f = with_small(
            "settings",
            {"settings": {"site_name": "x"},
             "settings_meta": {
                 "Site_Name": {"group": "a"},
                 "site_name": {"group": "b"}}},
            small_decl(1))
        expect_reject("settings-meta-collision", m, f)
        m, f = with_small(
            "settings",
            {"settings": {"site_name": "x"},
             "settings_meta": {
                 "site_name": {"group": "a", "bogus": 1}}},
            small_decl(1))
        expect_reject("settings-meta-unknown", m, f)

        # P2-7 exported_at chrono second layer.
        for label, value in (
                ("ea-leap-second", "2026-12-31T23:59:60Z"),
                ("ea-year-zero", "0000-01-01T00:00:00Z"),
                ("ea-lower-tz", "2026-01-01t00:00:00z"),
                ("ea-2101", "2101-01-01T00:00:00Z")):
            m, f = base()
            m["exported_at"] = value
            expect_accept(label, m, f)
        check("ea-leap-epoch",
              verify._parse_exported_at_round28(
                  "2026-12-31T23:59:60Z") == 1798761599)  # round29 chrono
        check("ea-year-zero-epoch",
              verify._parse_exported_at_round28(
                  "0000-01-01T00:00:00Z") == -62167219200)

        # P2-8 audit scrub mirror.
        m, f = with_chunk("admin_audit_logs", [
            {"id": 1, "admin_id": 1, "action": "a",
             "method": "GET",
             "uri": "/api/v1/secretpath/users?token=abc",
             "request_data": {
                 "password": "x", "ok": 1,
                 "nested": {"api_key": "y", "keep": 2}},
             "created_at": 1799000000}])
        out = expect_accept("audit-scrub", m, f)
        row = out[2]["admin_audit_logs"][0] if out else {}
        check("audit-scrub-form",
              row.get("uri")
              == "/api/v1/{secure_path}/users"
              and row.get("request_data")
              == {"ok": 1, "nested": {"keep": 2}}, row)

        # P2-8 duplicate-key narrowing.
        m, f = with_small(
            "settings",
            '{"settings": {"app_name": "a", '
            '"app_name": "b"}}',
            small_decl(1))
        expect_accept("dup-settings-map", m, f)
        plan_raw = json.dumps(plan)
        plan_raw = plan_raw[:-1] + \
            ', "mystery": 1, "mystery": 2}'
        m, f = with_small(
            "plans", '{"plans": [' + plan_raw + ']}',
            small_decl(1))
        expect_accept("dup-row-unknown", m, f)
        m, f = base()
        raw = json.dumps(m).replace(
            '"quarantine"',
            '"warnings": {"a": 1, "a": 2}, "quarantine"', 1)
        expect_accept("dup-warnings-inner", m, f,
                      raw_manifest=raw)
        m, f = base()
        raw = json.dumps(m).replace(
            '"bundle_format_version": 2',
            '"bundle_format_version": 2, '
            '"bundle_format_version": 2', 1)
        expect_reject("dup-manifest-top-known", m, f,
                      raw_manifest=raw)
        m, f = with_small(
            "settings",
            '{"settings": {"app_name": "x"}, '
            '"settings_meta": {"app_name": '
            '{"group": "a", "group": "b"}}}',
            small_decl(1))
        expect_reject("dup-settings-meta-entry", m, f)

        self.assertGreaterEqual(combos, 40)
        self.maxDiff = None
        self.assertEqual(crashes, [])


    def test_round29_verify_importer_parity11(self):
        """Round-29 D29-P2-1..7 regression shapes."""
        import hashlib
        from pathlib import Path as _P

        def sha(text):
            return hashlib.sha256(text.encode()).hexdigest()

        user = {"id": 1, "email": "a@example.com",
                "password": "x", "password_algo": None,
                "password_salt": None, "uuid": None,
                "token": None, "group_id": None,
                "plan_id": None, "expired_at": None,
                "created_at": 1799000000, "balance": 100}
        users_text = json.dumps(user) + chr(10)
        plan = {"id": 1, "group_id": 1,
                "transfer_enable": 100, "name": "P",
                "speed_limit": None, "device_limit": None,
                "content": None, "month_price": 100,
                "quarter_price": None,
                "half_year_price": None, "year_price": None,
                "two_year_price": None,
                "three_year_price": None,
                "onetime_price": None, "reset_price": None}
        crashes = []
        combos = 0

        def base():
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users",
                           "path": "users.jsonl",
                           "sha256": sha(users_text),
                           "rows": 1, "min_id": 1,
                           "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": [],
                               "reasons": {}},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        def run(manifest, files):
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                for name, content in files.items():
                    (d / name).write_text(content)
                (d / "manifest.json").write_text(
                    json.dumps(manifest))
                return verify.load_bundle(d)

        def expect_reject(label, manifest, files):
            nonlocal combos
            combos += 1
            try:
                run(manifest, files)
                crashes.append((label, "FALSE-GREEN"))
            except verify.BundleError:
                pass
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, type(exc).__name__,
                                str(exc)))

        def expect_accept(label, manifest, files):
            nonlocal combos
            combos += 1
            try:
                return run(manifest, files)
            except Exception as exc:  # noqa: BLE001
                crashes.append((label, "FALSE-RED",
                                type(exc).__name__, str(exc)))
                return None

        def check(label, cond, detail=None):
            nonlocal combos
            combos += 1
            if not cond:
                crashes.append((label, detail))

        def with_users(rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f["users.jsonl"] = text
            m["files"][0].update(
                sha256=sha(text), rows=len(rows),
                min_id=min(r["id"] for r in rows),
                max_id=max(r["id"] for r in rows))
            m["kinds"]["users"]["exported"] = len(rows)
            return m, f

        def with_small(kind, bj_obj, decl):
            m, f = base()
            bj = json.dumps(bj_obj)
            f["bundle.json"] = bj
            m["bundle_json_sha256"] = sha(bj)
            m["kinds"][kind] = decl
            return m, f

        def with_chunk(kind, rows):
            m, f = base()
            text = "".join(json.dumps(r) + chr(10)
                           for r in rows)
            f[kind + ".jsonl"] = text
            ids = [r["id"] for r in rows]
            m["files"].append(
                {"kind": kind, "path": kind + ".jsonl",
                 "sha256": sha(text), "rows": len(rows),
                 "min_id": min(ids), "max_id": max(ids)})
            m["kinds"][kind] = {
                "exported": len(rows),
                "files": [kind + ".jsonl"],
                "min_id": min(ids), "max_id": max(ids)}
            return m, f

        def small_decl(n):
            return {"exported": n, "files": ["bundle.json"]}

        # P2-1 both-reject non-ASCII-LDH domains.
        for label, email in (
                ("bidi", "a@\u05d0\u05d1.com"),
                ("zwnj", "a@\u0645\u06cc\u200c\u062e.com"),
                ("percent", "a@%65xample.com"),
                ("emoji", "a@\U0001f600.com"),
                ("symbol", "a@\u2603.com"),
                ("ignored", "a@exa\u00admple.com"),
                ("combining", "a@\u0301.com"),
                ("cherokee", "a@\u13b8\u13d7.com"),
                ("underscore", "a@ex_ample.com"),
                ("hyphen-edge", "a@-example.com"),
                ("empty-label", "a@example..com")):
            m, f = with_users([dict(user, email=email)])
            expect_reject("email-domain-" + label, m, f)
        m, f = with_users(
            [dict(user, email="A@XN--MNCHEN-3YA.DE")])
        out = expect_accept("email-punycode-upper", m, f)
        check("email-punycode-form",
              bool(out) and out[2]["users"][0]["email"]
              == "a@xn--mnchen-3ya.de", out)

        # P2-2 deep NUL iterative.
        for depth in (41, 120):
            nested = "x\x00y"
            for _ in range(depth):
                nested = [nested]
            m, f = with_small(
                "plans",
                {"plans": [dict(plan, content=nested)]},
                small_decl(1))
            expect_reject(f"nul-depth-{depth}", m, f)

        # P2-3 derived overwrite.
        m, f = with_users([dict(
            user, balance_debt=5, commission_debt=-3,
            traffic_remainder_u=9, traffic_remainder_d=9,
            online_count_version=7)])
        out = expect_accept("derived-user-zero", m, f)
        row = out[2]["users"][0] if out else {}
        check("derived-user-zero-form", all(
            row.get(k) == 0 for k in (
                "balance_debt", "commission_debt",
                "traffic_remainder_u", "traffic_remainder_d",
                "online_count_version")), row)
        order = {"id": 1, "user_id": 1, "plan_id": 1,
                 "type": 1, "period": "monthly",
                 "trade_no": "T1",
                 "callback_no": "manual_operation",
                 "manual_paid": False,
                 "created_at": 1799000000}
        m, f = with_chunk("orders", [
            order,
            dict(order, id=2, trade_no="T2",
                 callback_no="gw-1", manual_paid=True)])
        out = expect_accept("derived-manual-paid", m, f)
        rows = {r["id"]: r for r in out[2]["orders"]} \
            if out else {}
        check("derived-manual-paid-form",
              rows.get(1, {}).get("manual_paid") is True
              and rows.get(2, {}).get("manual_paid") is False,
              rows)
        clog = {"id": 1, "invite_user_id": 1, "user_id": 1,
                "trade_no": "T1", "order_amount": 100,
                "get_amount": 10,
                "is_legacy_duplicate": True,
                "created_at": 1799000000}
        m, f = with_chunk("commission_logs", [
            clog, dict(clog, id=2,
                       is_legacy_duplicate=False)])
        out = expect_accept("derived-legacy-dup", m, f)
        rows = {r["id"]: r
                for r in out[2]["commission_logs"]} \
            if out else {}
        check("derived-legacy-dup-form",
              rows.get(1, {}).get("is_legacy_duplicate")
              is False
              and rows.get(2, {}).get("is_legacy_duplicate")
              is True, rows)

        # P2-4 retention derivation.
        stat = {"id": 1, "user_id": 1,
                "server_rate_bps": 10000, "u": 1, "d": 1,
                "record_type": "d",
                "record_at": 1799000000 - 8 * 86400,
                "created_at": 1799000000}
        m, f = with_chunk("stat_users", [stat])
        del m["retention_cutoffs"]
        expect_reject("retention-derived-absent-key", m, f)
        m, f = with_chunk("stat_users", [stat])
        expect_reject("retention-derived-empty-dict", m, f)
        m, f = with_chunk("stat_users", [stat])
        m["retention_cutoffs"] = {"stat_users": None}
        expect_accept("retention-keep-all-null", m, f)
        m, f = with_chunk("stat_users", [stat])
        del m["exported_at"]
        expect_reject("retention-anchor-missing", m, f)
        audit = {"id": 1, "admin_id": 1, "action": "a",
                 "method": "GET", "uri": "/x",
                 "created_at": 1799000000 - 200 * 86400}
        m, f = with_chunk("admin_audit_logs", [audit])
        m["retention_cutoffs"] = {
            "stat_users": 1799000000}
        expect_reject("retention-partial-derived", m, f)

        # P2-5 declaration value layer.
        for label, mutate in (
                ("rewrites-old-int", {"rewrites": {
                    "trade_nos": [{"id": "x", "old": 1,
                                   "new": None}]}}),
                ("warning-obj", {"warning_examples": {
                    "a": [1, {"x": 1}]}}),
                ("dropped-other-id-obj",
                 {"dropped_other_rows": {"users": [
                     {"id": {}, "reason": "r",
                      "name": 3}]}}),
                ("hidden-name-int", {"hidden_plans": [
                    {"id": 1, "name": 2, "reason": 3}]}),
                ("retention-neg", {"retention": {
                    "stat_users_days": -5}}),
                ("retention-huge", {"retention": {
                    "audit_log_months": 999999}}),
                ("resumed-exported-obj", {"resumed_from": {
                    "exported_at": {"x": 1}}}),
                ("source-sha-short", {"source": {
                    "dump_sha256": "zz"}})):
            m, f = base()
            m.update(mutate)
            expect_reject("decl-" + label, m, f)
        m, f = base()
        m.update({
            "rewrites": {"trade_nos": [
                {"id": 1, "old": "a", "new": "b"}]},
            "warning_examples": {"a": [1, "x"]},
            "source": {"dump_sha256": "a" * 64},
            "retention": {"stat_users_days": 7,
                          "audit_log_months": 3}})
        expect_accept("decl-valid", m, f)

        # P2-6 leap second epoch.
        check("leap-epoch",
              verify._parse_exported_at_round28(
                  "2026-12-31T23:59:60Z") == 1798761599)
        check("leap-max-epoch",
              verify._parse_exported_at_round28(
                  "9999-12-31T23:59:60Z") == 253402300799)

        # P2-7 scrub first api segment only.
        for label, uri, want in (
                ("later-api", "/api/x/api/v1/secret/users",
                 "/api/x/api/v1/secret/users"),
                ("v3-first", "/api/v3/api/v2/secret/users",
                 "/api/v3/api/v2/secret/users"),
                ("normal", "/api/v1/secret/users",
                 "/api/v1/{secure_path}/users")):
            m, f = with_chunk("admin_audit_logs", [
                {"id": 1, "admin_id": 1, "action": "a",
                 "method": "GET", "uri": uri,
                 "created_at": 1799000000}])
            out = expect_accept("scrub-" + label, m, f)
            row = out[2]["admin_audit_logs"][0] if out else {}
            check("scrub-form-" + label,
                  row.get("uri") == want, row)

        self.assertGreaterEqual(combos, 40)
        self.maxDiff = None
        self.assertEqual(crashes, [])


    def test_round30_d_shapes(self):
        """Round-30 D30-P2-1..4 regression shapes."""
        import hashlib
        from pathlib import Path as _P
        import export_mysql

        def sha(text):
            return hashlib.sha256(text.encode()).hexdigest()

        user = {"id": 1, "email": "a@example.com",
                "password": "x", "password_algo": None,
                "password_salt": None, "uuid": None,
                "token": None, "group_id": None,
                "plan_id": None, "expired_at": None,
                "created_at": 1799000000, "balance": 100}
        users_text = json.dumps(user) + chr(10)

        def base():
            return {
                "bundle_format_version": 2,
                "bundle_json_sha256": sha("{}"),
                "files": [{"kind": "users",
                           "path": "users.jsonl",
                           "sha256": sha(users_text),
                           "rows": 1, "min_id": 1,
                           "max_id": 1}],
                "kinds": {"users": {"exported": 1,
                                    "files": ["users.jsonl"]}},
                "quarantine": {"count": 0, "files": [],
                               "reasons": {}},
                "retention_cutoffs": {},
                "exported_at": 1799000000,
            }, {"users.jsonl": users_text, "bundle.json": "{}"}

        def run(manifest, files):
            with tempfile.TemporaryDirectory() as td:
                d = _P(td)
                for name, content in files.items():
                    (d / name).write_text(content)
                (d / "manifest.json").write_text(
                    json.dumps(manifest))
                return verify.load_bundle(d)

        # D30-P2-2 commission truncation-collision key.
        m, f = base()
        _cl = {"invite_user_id": 1, "user_id": 1,
               "order_amount": 100, "get_amount": 10,
               "created_at": 1799000000,
               "updated_at": 1799000000}
        rows = [
            dict(_cl, id=1, trade_no="T" * 36 + "A"),
            dict(_cl, id=2, trade_no="T" * 36 + "B")]
        text = "".join(json.dumps(r) + chr(10) for r in rows)
        f["commission_logs.jsonl"] = text
        m["files"].append(
            {"kind": "commission_logs",
             "path": "commission_logs.jsonl",
             "sha256": sha(text), "rows": 2,
             "min_id": 1, "max_id": 2})
        m["kinds"]["commission_logs"] = {
            "exported": 2,
            "files": ["commission_logs.jsonl"],
            "min_id": 1, "max_id": 2}
        out = run(m, f)
        flags = [r["is_legacy_duplicate"]
                 for r in out[2]["commission_logs"]]
        self.assertEqual(flags, [False, True])

        # D30-P2-3 tolerant values reject (verify side).
        for label, mutate in (
                ("cutoff-string", {"retention_cutoffs": {
                    "stat_users": "1799000000"}}),
                ("cutoff-bool", {"retention_cutoffs": {
                    "stat_users": True}}),
                ("cutoff-huge", {"retention_cutoffs": {
                    "stat_users": 10 ** 30}}),
                ("exported-float", {"exported_at": 1799000000.5}),
                ("anchor-range", {"exported_at": 253402300800})):
            m, f = base()
            m.update(mutate)
            with self.assertRaises(verify.BundleError, msg=label):
                run(m, f)

        # D30-P2-4 declaration layer 2.
        for label, mutate in (
                ("rewrites-dual-id", {"rewrites": {
                    "trade_nos": [{"id": 1, "user_id": "x",
                                   "old": "a", "new": "b"}]}}),
                ("override-idn-new", {"admin_override": {
                    "new_email": "a@fa\u00df.de"}}),
                ("override-idn-other", {"admin_override": {
                    "other_admin_emails": ["a@ex_ample.com"]}}),
                ("decl-nul", {"warning_examples": {
                    "a": ["x\x00y"]}})):
            m, f = base()
            m.update(mutate)
            with self.assertRaises(verify.BundleError, msg=label):
                run(m, f)
        # old_email IDN declaration is exempt (replaced original).
        m, f = base()
        m["admin_override"] = {
            "old_email": "a@fa\u00df.de",
            "new_email": "a@example.com",
            "other_admin_emails": ["b@xn--mnchen-3ya.de"]}
        run(m, f)

        # D30-P2-1 exporter isolates non-LDH rows.
        self.assertFalse(
            export_mysql._email_domain_ascii_ldh_round30(
                "a@fa\u00df.de"))
        self.assertFalse(
            export_mysql._email_domain_ascii_ldh_round30(
                "a@ex_ample.com"))
        self.assertFalse(
            export_mysql._email_domain_ascii_ldh_round30(
                "a@example.com."))
        self.assertTrue(
            export_mysql._email_domain_ascii_ldh_round30(
                "a@xn--mnchen-3ya.de"))

    def test_manifest_hash_fields_floor(self):
        v = verify.Verifier(target=None)
        v.check_kind("users", [], {"count": 0, "hash_fields": [["id", "int"]]})
        names = {c["name"]: c["status"] for c in v.checks}
        self.assertEqual(names.get("users.hash_fields"), "fail")


class TestTargetIsoTimestamps(unittest.TestCase):
    def test_timezone_aware_iso_values_decode_to_the_same_instant(self):
        for raw in ("2023-11-14T22:13:20Z", "2023-11-14T22:13:20+00:00",
                    "2023-11-15T06:13:20+08:00", "1700000000", 1700000000):
            with self.subTest(raw=raw):
                self.assertEqual(verify._decode_value(raw, "ts"), 1700000000)
        self.assertIsNone(verify._decode_value(None, "ts"))
        self.assertIsNone(verify._decode_value("2023-11-14T22:13:20", "ts"))
        with self.assertRaises(verify.TargetError):
            verify._decode_value("unknown date", "ts")

    def test_sqlite_target_reads_iso_timestamp_cells(self):
        with tempfile.TemporaryDirectory(prefix="verify-iso-") as directory:
            db = Path(directory) / "target.db"
            with sqlite3.connect(db) as conn:
                conn.execute("CREATE TABLE events (id INTEGER PRIMARY KEY, occurred_at TEXT)")
                conn.executemany("INSERT INTO events VALUES (?, ?)", (
                    (1, "2023-11-14T22:13:20Z"),
                    (2, "2023-11-15T06:13:20+08:00")))
            conn.close()
            target = verify.SqliteTarget(db)
            try:
                rows = target.fetch_chunk("events", (
                    ("id", "id", "int"), ("occurred_at", "occurred_at", "ts")),
                    "id", 1, 2)
                self.assertEqual(rows, [
                    {"id": 1, "occurred_at": 1700000000},
                    {"id": 2, "occurred_at": 1700000000}])
            finally:
                target.conn.close()


class TestVerifierCompatibility(unittest.TestCase):
    def test_legacy_orphan_declarations_survive_empty_exporter_fields(self):
        legacy = [{"order_id": 103, "old_plan_id": 999}]
        expected = [{"order_id": 103, "missing_plan_id": 999}]
        for extra in ({}, {"orphans": {}},
                      {"orphans": {"orders_missing_plan": []}}):
            with self.subTest(extra=extra):
                manifest = {"orphan_plan_orders": legacy, **extra}
                self.assertEqual(verify._normalize_orphans(manifest)["orders_missing_plan"], expected)
        with self.assertRaises(verify.BundleError):
            verify._normalize_orphans({"orphan_plan_orders": legacy,
                                       "orphans": {"orders_missing_plan": expected}})

    def test_scaled_rates_keep_rounding_and_saturate_finite_limits(self):
        for raw, expected in ((1.25, 12500), (-1.25, -12500),
                              (0.00025, 3), (1e308, 9_000_000_000_000_000_000),
                              (-1e308, -9_000_000_000_000_000_000)):
            with self.subTest(raw=raw, helper="multiplier"):
                self.assertEqual(verify._decimal_to_bps_round26(raw), expected)
        for raw, expected in ((1.25, 125), (0.125, 13), (-1.25, 0),
                              (1e308, 10000), (-1e308, 0)):
            with self.subTest(raw=raw, helper="percent"):
                self.assertEqual(verify._percent_to_bps_round26(raw), expected)

    def test_iso_target_retains_the_bundle_timestamp_range(self):
        from datetime import datetime
        for raw in ("2101-01-01T00:00:00Z", "9999-12-31T23:59:59Z"):
            epoch = int(datetime.fromisoformat(raw.replace("Z", "+00:00")).timestamp())
            with self.subTest(raw=raw):
                self.assertEqual(verify.ts_or_none(epoch), epoch)
                self.assertEqual(verify._decode_value(raw, "ts"), epoch)


class TestTargetLifecycle(unittest.TestCase):
    class ProcessFixture:
        def __init__(self, output="", timeout_once=False):
            self.stdin = io.StringIO()
            self.stdout = io.StringIO(output)
            self.timeout_once = timeout_once
            self.wait_calls = 0
            self.kill_calls = 0

        def poll(self):
            return None

        def wait(self, timeout=None):
            self.wait_calls += 1
            if self.timeout_once and self.wait_calls == 1:
                raise subprocess.TimeoutExpired("local-process-fixture", timeout)
            return 0

        def kill(self):
            self.kill_calls += 1

    def test_psql_eof_keeps_an_ordinary_diagnostic(self):
        target = verify.PsqlTarget("dbname=local_fixture")
        target._proc = self.ProcessFixture("psql: local fixture connection ended\n")
        self.addCleanup(target.close)
        with self.assertRaisesRegex(verify.TargetError, "local fixture connection ended"):
            target._raw("SELECT 1")

    def test_psql_session_requests_a_repeatable_read_only_snapshot(self):
        from unittest.mock import patch
        marker = verify.PsqlTarget._MARKER
        process = self.ProcessFixture(f"{marker}\n{marker}\n1\n{marker}\n")
        target = verify.PsqlTarget("dbname=local_fixture")
        self.addCleanup(target.close)
        with patch.object(verify.subprocess, "Popen", return_value=process):
            self.assertEqual(target.count("v2_user"), 1)
        self.assertIn("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;",
                      process.stdin.getvalue())

    def test_psql_close_reaps_processes_and_closes_both_pipes(self):
        for timeout in (False, True):
            with self.subTest(timeout=timeout):
                process = self.ProcessFixture(timeout_once=timeout)
                target = verify.PsqlTarget("dbname=local_fixture")
                target._proc = process
                target.close()
                self.assertEqual(process.wait_calls, 2 if timeout else 1)
                self.assertEqual(process.kill_calls, 1 if timeout else 0)
                self.assertTrue(process.stdin.closed)
                self.assertTrue(process.stdout.closed)
                target.close()

    def test_main_closes_sqlite_after_normal_verification(self):
        from unittest.mock import patch
        loaded = (1, None, {}, {"bundle_file": "local-fixture"})
        target = verify.SqliteTarget(":memory:")
        try:
            with patch.object(verify, "load_bundle", return_value=loaded), \
                    patch.object(verify, "SqliteTarget", return_value=target), \
                    redirect_stdout(io.StringIO()):
                self.assertEqual(verify.main(["--bundle", "local-fixture", "--target", "sqlite",
                                              "--sqlite-db", ":memory:"]), 0)
            with self.assertRaises(sqlite3.ProgrammingError):
                target.conn.execute("SELECT 1")
        finally:
            target.conn.close()

    def test_main_closes_target_after_a_file_read_error(self):
        from unittest.mock import Mock, patch
        target = Mock(kind="sqlite")
        loaded = (1, None, {}, {"bundle_file": "local-fixture"})
        with patch.object(verify, "load_bundle", return_value=loaded), \
                patch.object(verify, "SqliteTarget", return_value=target), \
                patch.object(verify.Verifier, "check_manifest_integrity",
                             side_effect=OSError("local fixture read failed")):
            with self.assertRaisesRegex(OSError, "local fixture read failed"):
                verify.main(["--bundle", "local-fixture", "--target", "sqlite",
                             "--sqlite-db", ":memory:"])
        target.close.assert_called_once_with()


class TestPsqlDsnParameters(unittest.TestCase):
    def test_multi_host_uri_keeps_each_host_and_port_position(self):
        for authority, hosts, ports in (
            ("FIRST.invalid:05432,second.invalid:5433", "FIRST.invalid,second.invalid", "05432,5433"),
            ("first.invalid,second.invalid:5433,third.invalid:", "first.invalid,second.invalid,third.invalid", ",5433,"),
            ("first.invalid,second.invalid", "first.invalid,second.invalid", ","),
            ("[::1]:5432,[fe80::2%25fixture]:5433", "::1,fe80::2%fixture", "5432,5433"),
            ("%2Ftmp%2FLocalPG:5432,[::2],SECOND.invalid:5433", "/tmp/LocalPG,::2,SECOND.invalid", "5432,,5433"),
            (",first.invalid,", ",first.invalid,", ",,"),
        ):
            with self.subTest(authority=authority):
                self.assertEqual(verify.PsqlTarget._dsn_env(
                    f"postgresql://reader:authority-fixture@{authority}/fixture"),
                    ({"PGUSER": "reader", "PGPASSWORD": "authority-fixture", "PGHOST": hosts,
                      "PGPORT": ports, "PGDATABASE": "fixture"}, None))

    def test_multi_host_uri_query_overrides_authority_and_preserves_dbname(self):
        lead = "postgresql://reader:authority-fixture@first.invalid:5432,second.invalid:5433"
        self.assertEqual(verify.PsqlTarget._dsn_env(lead + "//fixture#name"), (
            {"PGUSER": "reader", "PGPASSWORD": "authority-fixture", "PGHOST": "first.invalid,second.invalid",
             "PGPORT": "5432,5433", "PGDATABASE": "/fixture#name"}, None))
        self.assertEqual(verify.PsqlTarget._dsn_env(lead + "/fixture"
            "?host=override.invalid&port=%35%34%33%32&user=query-reader&dbname=literal%3Dname"
            "&password=first-fixture&password=last+fixture"), (
            {"PGUSER": "query-reader", "PGPASSWORD": "last+fixture", "PGHOST": "override.invalid",
             "PGPORT": "5432", "PGDATABASE": "literal=name"}, None))

    def test_multi_host_uri_fallback_passes_both_hosts_and_no_password_on_argv(self):
        from unittest.mock import patch
        prefix = "postgresql://reader:authority-fixture@[::1]:5432,second.invalid:5433/fixture"
        for final, expected in (("last%2Bfixture", "last+fixture"), ("", "")):
            with self.subTest(explicit_empty=not expected):
                dsn = prefix + "?target_session_attrs=read-write&password=first-fixture&password=" + final
                target = verify.PsqlTarget(dsn)
                marker = target._MARKER
                process = TestTargetLifecycle.ProcessFixture(f"{marker}\n{marker}\n1\n{marker}\n")
                with patch.dict(os.environ, {"MIGRATE_VERIFY_DSN": dsn, "PGPASSWORD": "inherited-fixture"}, clear=True), \
                        patch.object(verify.subprocess, "Popen", return_value=process) as popen:
                    try:
                        self.assertEqual(target.count("v2_user"), 1)
                        args, kwargs = popen.call_args
                        self.assertEqual(args[0][1:3], ["-d",
                            "postgresql://reader@[::1]:5432,second.invalid:5433/fixture"
                            "?target_session_attrs=read-write"])
                        self.assertEqual(kwargs["env"], {"PGPASSWORD": expected})
                    finally:
                        target.close()

    def test_multi_host_uri_keeps_explicit_empty_authority_password(self):
        lead = "postgresql://reader:@first.invalid:5432,second.invalid:5433/fixture"
        env, argv = verify.PsqlTarget._dsn_env(lead)
        self.assertIsNone(argv)
        self.assertEqual(env["PGPASSWORD"], "")
        self.assertEqual(verify.PsqlTarget._dsn_env(lead + "?target_session_attrs=read-write"),
            ({"PGPASSWORD": ""}, "postgresql://reader@first.invalid:5432,second.invalid:5433/fixture"
             "?target_session_attrs=read-write"))

    def test_bad_uri_escape_or_bracket_is_rejected_without_the_original_dsn(self):
        from unittest.mock import patch
        for suffix in ("reader:credential-fixture@[::1/fixture",
                       "reader:credential-fixture@localhost/fixture?password=bad%ZZ",
                       "reader:credential-fixture@localhost/fixture?password=bad%00",
                       "reader:credential-fixture@localhost/fixture?password=bad%FF"):
            with self.subTest(suffix=suffix), patch.object(verify.subprocess, "Popen") as popen:
                with self.assertRaisesRegex(verify.TargetError, r"^invalid DSN: (invalid|connection)") as error:
                    verify.PsqlTarget("postgresql://" + suffix)._session()
                self.assertNotIn("credential-fixture", str(error.exception))
                self.assertNotIn("bad%", str(error.exception))
                popen.assert_not_called()

    def test_query_only_unknown_options_preserve_libpq_uri_structure(self):
        from urllib.parse import unquote
        for scheme in ("postgresql", "postgres"):
            for path in ("", "/", "/ordinary-db"):
                with self.subTest(scheme=scheme, path=path):
                    dsn = (scheme + "://" + path + "?service=ordinary-fixture"
                           "&target_session_attrs=read-write&application_name=reader+fixture"
                           "&sslmode=&password=discarded-fixture&password=query%2Bfixture")
                    env, argv = verify.PsqlTarget._dsn_env(dsn)
                    self.assertEqual(env, {"PGPASSWORD": "query+fixture"})
                    self.assertEqual(argv, scheme + "://" + path +
                        "?service=ordinary-fixture&target_session_attrs=read-write"
                        "&application_name=reader%2Bfixture&sslmode=")
                    self.assertNotIn("password=", argv)
                    for secret in ("discarded-fixture", "query+fixture"):
                        self.assertNotIn(secret, unquote(argv))

    def test_query_parameters_override_authority_and_path(self):
        env, argv = verify.PsqlTarget._dsn_env(
            "postgresql://authority-user@authority-host:5432/authority-db"
            "?host=%2Ftmp%2Flocal-pg&hostaddr=127.0.0.2&port=55321"
            "&user=query-user&dbname=query-db&sslmode=require"
            "&application_name=local-reader&connect_timeout=5"
            "&options=-c%20search_path%3Dpublic")
        self.assertIsNone(argv)
        self.assertEqual(env, {
            "PGHOST": "/tmp/local-pg", "PGHOSTADDR": "127.0.0.2",
            "PGPORT": "55321", "PGUSER": "query-user",
            "PGDATABASE": "query-db", "PGSSLMODE": "require",
            "PGAPPNAME": "local-reader", "PGCONNECT_TIMEOUT": "5",
            "PGOPTIONS": "-c search_path=public"})

    def test_query_only_unix_socket_url_keeps_connection_identity(self):
        env, argv = verify.PsqlTarget._dsn_env(
            "postgresql:///postgres?host=%2Ftmp%2Flocal-pg&port=55321&user=builder")
        self.assertIsNone(argv)
        self.assertEqual(env, {"PGHOST": "/tmp/local-pg", "PGPORT": "55321",
                               "PGUSER": "builder", "PGDATABASE": "postgres"})

    def test_query_values_keep_blanks_last_duplicate_and_literal_plus(self):
        env, argv = verify.PsqlTarget._dsn_env(
            "postgresql://authority-user@authority-host:5432/authority-db"
            "?host=first&host=&port=&user=&dbname=&application_name=reader+fixture"
            "&password=first-fixture&password=last+fixture")
        self.assertIsNone(argv)
        self.assertEqual(env, {"PGHOST": "", "PGPORT": "", "PGUSER": "",
                               "PGDATABASE": "", "PGAPPNAME": "reader+fixture",
                               "PGPASSWORD": "last+fixture"})

    def test_query_password_overrides_authority_even_when_empty(self):
        for query, expected in (("query%2Bfixture", "query+fixture"), ("", "")):
            with self.subTest(query=query):
                env, argv = verify.PsqlTarget._dsn_env(
                    "postgresql://reader:authority-fixture@localhost/postgres"
                    "?password=" + query)
                self.assertIsNone(argv)
                self.assertEqual(env["PGPASSWORD"], expected)

    def test_unknown_libpq_option_uses_password_free_fallback(self):
        from urllib.parse import unquote
        dsn = ("postgresql://reader:authority-fixture@localhost:5432/postgres"
               "?host=%2Ftmp%2Flocal-pg&port=55321&target_session_attrs=read-write"
               "&application_name=reader+fixture&options=-c%20search_path%3Dpublic"
               "&password=discarded-fixture&password=query%2Bfixture&sslmode=")
        env, argv = verify.PsqlTarget._dsn_env(dsn)
        self.assertEqual(env, {"PGPASSWORD": "query+fixture"})
        self.assertEqual(argv,
            "postgresql://reader@localhost:5432/postgres"
            "?host=%2Ftmp%2Flocal-pg&port=55321&target_session_attrs=read-write"
            "&application_name=reader%2Bfixture&options=-c%20search_path%3Dpublic&sslmode=")
        for secret in ("authority-fixture", "discarded-fixture", "query+fixture"):
            self.assertNotIn(secret, unquote(argv))
        self.assertNotIn("password=", argv)

    def test_split_dsn_keeps_blank_options_and_query_password_precedence(self):
        safe, password = verify.PsqlTarget._split_dsn(
            "postgresql://reader:authority-fixture@[::1]:55432/postgres"
            "?target_session_attrs=read-write&password=first-fixture&password="
            "&application_name=reader+fixture&sslmode=")
        self.assertEqual(password, "")
        self.assertEqual(safe,
            "postgresql://reader@[::1]:55432/postgres"
            "?target_session_attrs=read-write&application_name=reader%2Bfixture&sslmode=")
        self.assertNotIn("fixture@", safe)
        self.assertNotIn("password=", safe)

    def test_unknown_option_password_only_reaches_subprocess_environment(self):
        from unittest.mock import patch
        for password in ("query+fixture", ""):
            with self.subTest(password=password):
                marker = verify.PsqlTarget._MARKER
                process = TestTargetLifecycle.ProcessFixture(
                    f"{marker}\n{marker}\n1\n{marker}\n")
                target = verify.PsqlTarget(
                    "postgresql://reader:authority-fixture@localhost/postgres"
                    "?target_session_attrs=read-write&password=" + password)
                with patch.dict(os.environ, {"PGPASSWORD": "inherited-fixture"}, clear=True), \
                        patch.object(verify.subprocess, "Popen", return_value=process) as popen:
                    try:
                        self.assertEqual(target.count("v2_user"), 1)
                        args, kwargs = popen.call_args
                        self.assertIn("target_session_attrs=read-write", " ".join(args[0]))
                        self.assertNotIn("password=", " ".join(args[0]))
                        self.assertNotIn("authority-fixture", " ".join(args[0]))
                        self.assertNotIn("query+fixture", " ".join(args[0]))
                        self.assertNotIn("inherited-fixture", " ".join(args[0]))
                        self.assertEqual(kwargs["env"]["PGPASSWORD"], password)
                    finally:
                        target.close()

    def test_known_query_identity_reaches_environment_without_dsn_argv(self):
        from unittest.mock import patch
        marker = verify.PsqlTarget._MARKER
        process = TestTargetLifecycle.ProcessFixture(f"{marker}\n{marker}\n1\n{marker}\n")
        target = verify.PsqlTarget(
            "postgresql://authority-reader@localhost/postgres"
            "?host=%2Ftmp%2Flocal-pg&port=55321&user=query-reader&password=query-fixture")
        with patch.dict(os.environ, {}, clear=True), \
                patch.object(verify.subprocess, "Popen", return_value=process) as popen:
            try:
                self.assertEqual(target.count("v2_user"), 1)
                args, kwargs = popen.call_args
                self.assertEqual(args[0], [target.psql, "-X", "-w", "-v", "ON_ERROR_STOP=1", "-A", "-t",
                                          "-F", "\t", "-P", "pager=off"])
                self.assertEqual(kwargs["env"], {
                    "PGHOST": "/tmp/local-pg", "PGPORT": "55321", "PGUSER": "query-reader",
                    "PGDATABASE": "postgres", "PGPASSWORD": "query-fixture"})
            finally:
                target.close()

    def test_keyword_dsn_mapping_and_password_stripping_are_preserved(self):
        self.assertEqual(verify.PsqlTarget._dsn_env(
            "host='/tmp/local pg' port=55321 user=reader dbname=postgres "
            "password='local\\'fixture' sslmode=require application_name=reader"),
            ({"PGHOST": "/tmp/local pg", "PGPORT": "55321", "PGUSER": "reader",
              "PGDATABASE": "postgres", "PGPASSWORD": "local'fixture",
              "PGSSLMODE": "require", "PGAPPNAME": "reader"}, None))
        self.assertEqual(verify.PsqlTarget._dsn_env(
            "host=localhost dbname=postgres target_session_attrs=read-write password=local-fixture"),
            ({"PGPASSWORD": "local-fixture"},
             "host=localhost dbname=postgres target_session_attrs=read-write"))

    def test_keyword_fallback_keeps_all_non_password_options(self):
        dsn = ("password=first-fixture host=localhost password = 'middle-fixture' "
               "dbname=postgres target_session_attrs=read-write "
               r"application_name='local  reader' options=one\ two "
               r"password='final \ backslash\\ quote\' fixture'")
        expected = ("host=localhost dbname=postgres target_session_attrs=read-write "
                    r"application_name='local  reader' options=one\ two")
        password = "final  backslash\\ quote' fixture"
        self.assertEqual(verify.PsqlTarget._dsn_env(dsn),
                         ({"PGPASSWORD": password}, expected))
        self.assertEqual(verify.PsqlTarget._split_dsn(dsn), (expected, password))

    def test_keyword_known_options_decode_unquoted_escapes_and_url_text(self):
        self.assertEqual(verify.PsqlTarget._dsn_env(
            r"host=localhost dbname=postgres application_name=local\ reader\\fixture "
            r"password='ordinary://fixture value'"),
            ({"PGHOST": "localhost", "PGDATABASE": "postgres",
              "PGAPPNAME": "local reader\\fixture",
              "PGPASSWORD": "ordinary://fixture value"}, None))
        self.assertEqual(verify.PsqlTarget._dsn_env(
            "host=localhost application_name='' password="),
            ({"PGHOST": "localhost", "PGAPPNAME": "", "PGPASSWORD": ""}, None))

    def test_keyword_fallback_child_gets_only_the_final_password(self):
        from unittest.mock import patch
        for final, expected in (("''", ""), ("last-fixture", "last-fixture")):
            with self.subTest(explicit_empty=not expected):
                dsn = ("host=localhost password=previous-fixture dbname=postgres "
                       "target_session_attrs=read-write password = " + final)
                marker = verify.PsqlTarget._MARKER
                process = TestTargetLifecycle.ProcessFixture(f"{marker}\n{marker}\n1\n{marker}\n")
                target = verify.PsqlTarget(dsn)
                inherited = {"MIGRATE_VERIFY_DSN": dsn, "PGPASSWORD": "inherited-fixture"}
                with patch.dict(os.environ, inherited, clear=True), \
                        patch.object(verify.subprocess, "Popen", return_value=process) as popen:
                    try:
                        self.assertEqual(target.count("v2_user"), 1)
                        args, kwargs = popen.call_args
                        argv = " ".join(args[0])
                        self.assertIn("-w", args[0])
                        self.assertIn("target_session_attrs=read-write", argv)
                        self.assertNotIn("password", argv)
                        self.assertNotIn("previous-fixture", argv)
                        self.assertNotIn("last-fixture", argv)
                        self.assertEqual(kwargs["env"]["PGPASSWORD"], expected)
                        self.assertNotIn("MIGRATE_VERIFY_DSN", kwargs["env"])
                    finally:
                        target.close()

    def test_keyword_invalid_syntax_is_rejected_with_no_dsn_in_error(self):
        from unittest.mock import patch
        for dsn in ("host=localhost password='unterminated-fixture",
                    "host=localhost trailing-fragment",
                    "leading-fragment host=localhost",
                    "host=local\x00host password=nul-fixture"):
            with self.subTest(dsn=dsn), patch.object(
                    verify.subprocess, "Popen", side_effect=AssertionError("started psql")) as popen:
                with self.assertRaises(verify.TargetError) as error:
                    verify.PsqlTarget(dsn)._session()
                self.assertIn("invalid DSN", str(error.exception))
                self.assertNotIn("fixture", str(error.exception))
                self.assertNotIn("fragment", str(error.exception))
                popen.assert_not_called()


class TestPsqlProtocol(unittest.TestCase):
    @staticmethod
    def _encoded_cell(value):
        # Evaluate the generated scalar SQL with PostgreSQL's documented
        # 76-column base64 wrapping. Only its ::text cast needs a SQLite shim.
        with sqlite3.connect(":memory:") as conn:
            conn.create_function("convert_to", 2,
                lambda text, encoding: None if text is None else text.encode(encoding))
            conn.create_function("encode", 2,
                lambda data, _encoding: None if data is None else
                base64.encodebytes(data).decode("ascii").rstrip("\n"))
            conn.create_function("chr", 1, chr)
            expression = verify._b64encode_text("?").replace("::text", "")
            return conn.execute("SELECT " + expression, (value,)).fetchone()[0]

    def _roundtrip_cell(self, value, typ):
        encoded = self._encoded_cell(value)
        self.assertNotIn("\n", encoded)
        marker = verify.PsqlTarget._MARKER
        process = TestTargetLifecycle.ProcessFixture(f"{encoded}\n{marker}\n")
        target = verify.PsqlTarget("dbname=local-fixture")
        target._proc = process
        try:
            rows = target._raw("SELECT ordinary_cell")
            self.assertEqual(len(rows), 1)
            return target._decode_row((("value", "ordinary_cell", typ),), rows[0])["value"]
        finally:
            target.close()

    def test_long_utf8_cell_stays_in_one_protocol_record(self):
        value = "普通说明\n下一行\t保留空白 " * 120
        self.assertGreater(len(value.encode("utf-8")), 2000)
        self.assertEqual(self._roundtrip_cell(value, "str"), value)

    def test_long_json_cell_stays_in_one_protocol_record(self):
        value = {"说明": "普通内容\n换行\t制表 " * 120, "金额": 9007199254740993}
        text = json.dumps(value, ensure_ascii=False)
        self.assertGreater(len(text.encode("utf-8")), 2000)
        self.assertEqual(self._roundtrip_cell(text, "json"), value)

    def test_empty_and_null_cells_remain_distinct(self):
        for typ in ("str", "json"):
            with self.subTest(typ=typ):
                self.assertEqual(self._encoded_cell(""), "")
                self.assertEqual(self._encoded_cell(None), verify.NULL_SENTINEL)
                self.assertEqual(verify.PsqlTarget("dbname=local-fixture")._decode_row(
                    (("empty", "empty", typ), ("null", "null", typ)),
                    ("", verify.NULL_SENTINEL)), {"empty": "", "null": None})

    def test_literal_null_marker_roundtrips_as_a_string(self):
        self.assertNotEqual(self._encoded_cell(r"\N"), verify.NULL_SENTINEL)
        self.assertEqual(self._roundtrip_cell(r"\N", "str"), r"\N")

    def test_settings_stream_errors_redact_plain_and_encoded_values(self):
        path = TestGeneratedImportRows.PATH
        encoded = self._encoded_cell(path)
        name = self._encoded_cell("secure_path")
        null = verify.NULL_SENTINEL
        marker = verify.PsqlTarget._MARKER
        valid_row = f"{name}\t{encoded}\t{null}\t{null}\n"
        for label, output in (
                ("partial result then EOF", valid_row + f"psql: {path}\n"),
                ("invalid encoding", valid_row + f"{name}\t{encoded}!\t{null}\t{null}\n{marker}\n"),
                ("short row", valid_row + f"{name}\t{encoded}\n{marker}\n")):
            with self.subTest(case=label):
                target = verify.PsqlTarget("dbname=local-fixture")
                target._proc = TestTargetLifecycle.ProcessFixture(output)
                with self.assertRaisesRegex(verify.TargetError, "^could not read target settings$") as ctx:
                    try:
                        target.fetch_chunk("v2_settings", KIND_SPECS["settings"]["fields"],
                                           "name", None, None)
                    finally:
                        target.close()
                self.assertNotIn(path, str(ctx.exception))
                self.assertNotIn(encoded, str(ctx.exception))
                self.assertTrue(ctx.exception.__suppress_context__)

    def test_checks_after_interrupted_settings_stream_still_report_failure(self):
        path = TestGeneratedImportRows.PATH
        encoded = self._encoded_cell(path)
        target = verify.PsqlTarget("dbname=local-fixture")
        process = TestTargetLifecycle.ProcessFixture(f"psql: {path} {encoded}\n")
        target._proc = process
        verifier = verify.Verifier(target)
        try:
            verifier.check_kind("settings", [])
            process.stdin.close()
            verifier.check_kind("plans", [])
        finally:
            target.close()
        self.assertEqual([c["name"] for c in verifier.failed],
                         ["settings.counts.target", "plans.counts.target"])
        report = json.dumps(verify.build_report(verifier, {}))
        self.assertNotIn(path, report)
        self.assertNotIn(encoded, report)

    @staticmethod
    def _empty_table_rows(sql):
        if sql.startswith("SELECT COUNT(*)"):
            return [["0"]]
        # psql's default representation of SQL NULL is a blank line,
        # which the line protocol skips. Explicit SQL markers stay rows.
        return [[verify.NULL_SENTINEL]] if (
            "COALESCE(" in sql and f"'{verify.NULL_SENTINEL}'" in sql) else []

    def test_minimum_timestamp_preserves_an_empty_table_null(self):
        from unittest.mock import patch
        target = verify.PsqlTarget("dbname=local-fixture")
        with patch.object(target, "_run", side_effect=self._empty_table_rows):
            self.assertIsNone(target.min_ts("v2_stat_user", "record_at"))

    def test_empty_table_retention_reports_no_rows_instead_of_raising(self):
        from unittest.mock import patch
        target = verify.PsqlTarget("dbname=local-fixture")
        verifier = verify.Verifier(target=target)
        with patch.object(target, "_run", side_effect=self._empty_table_rows):
            verifier.check_retention({"retention_cutoffs": {"stat_users": 1700000000}})
        self.assertEqual(verifier.checks, [{
            "name": "retention.stat_users", "status": "pass", "detail": "no rows retained"}])

    def test_minimum_timestamp_retains_epoch_values_and_missing_rows_are_not_null(self):
        from unittest.mock import patch
        target = verify.PsqlTarget("dbname=local-fixture")
        for epoch in (0, 1700000000, 253402300799):
            with self.subTest(epoch=epoch), patch.object(target, "_run", return_value=[[str(epoch)]]):
                self.assertEqual(target.min_ts("v2_stat_user", "record_at"), epoch)
        with patch.object(target, "_run", return_value=[]), self.assertRaises(IndexError):
            target.min_ts("v2_stat_user", "record_at")

    def test_psql_startup_ignores_interactive_configuration(self):
        from unittest.mock import patch
        marker = verify.PsqlTarget._MARKER
        process = TestTargetLifecycle.ProcessFixture(f"{marker}\n{marker}\n1\n{marker}\n")
        target = verify.PsqlTarget("dbname=local-fixture")
        with patch.object(verify.subprocess, "Popen", return_value=process) as popen:
            try:
                self.assertEqual(target.count("ordinary_table"), 1)
                self.assertIn("-X", popen.call_args.args[0])
            finally:
                target.close()


if __name__ == "__main__":
    unittest.main()
